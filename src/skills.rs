//! Trusted directories of Agent Skills. Hosts select the roots for each turn.
//! Discovery reads YAML metadata. Instructions and supporting text are loaded on demand.

mod tools;

use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;

use anyhow::{Context, bail, ensure};
use cap_std::fs::{Dir, File};
use serde::Deserialize;

const MAX_SKILLS: usize = 128;
const HEADER_BYTES: u64 = 8192;
const TEXT_BYTES: u64 = 64 * 1024;

/// Where the host found this skill. A project or shared root must be explicitly trusted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Home,
    Project,
    Shared,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Self::Home => "home",
            Self::Project => "project",
            Self::Shared => "shared",
        }
    }
}

#[derive(Deserialize)]
struct Header {
    name: String,
    description: String,
}

/// A SKILL.md entry rooted at an open directory, independent of the process cwd.
pub struct Skill {
    header: Header,
    dir: Dir,
    source: Source,
}

impl Skill {
    pub fn name(&self) -> &str {
        &self.header.name
    }

    pub fn description(&self) -> &str {
        &self.header.description
    }

    pub fn source(&self) -> Source {
        self.source
    }

    /// Read only this skill's instructions. Reject metadata changes since discovery.
    pub fn instructions(&self) -> anyhow::Result<String> {
        let (header, reader) = header(&self.dir)?;
        ensure!(header.name == self.name() && header.description == self.description(), "Skill metadata changed");
        let body = text(reader)?;
        ensure!(!body.trim().is_empty(), "Empty skill instructions");
        Ok(body)
    }

    /// Read a bounded UTF-8 resource. Scripts are returned as text and never launched.
    pub fn read_file(&self, path: &str) -> anyhow::Result<String> {
        ensure!(path.len() <= 1024 && !path.contains(['\\', ':']), "Expected a relative skill file");
        let parts: Vec<_> = path.split('/').collect();
        ensure!(
            matches!(parts[0], "references" | "assets" | "scripts") && (2..=16).contains(&parts.len()),
            "Use references/, assets/ or scripts/ inside the skill"
        );
        ensure!(
            parts.iter().all(|p| !p.is_empty()
                && !p.starts_with('.')
                && !p.ends_with(['.', ' '])
                && !p.chars().any(char::is_control)),
            "Invalid skill file path"
        );
        let mut dir = directory(&self.dir, parts[0])?;
        for part in &parts[1..parts.len() - 1] {
            dir = directory(&dir, part)?;
        }
        text(regular_file(&dir, parts[parts.len() - 1])?)
    }
}

fn directory(parent: &Dir, name: &str) -> anyhow::Result<Dir> {
    ensure!(parent.symlink_metadata(name)?.is_dir(), "Expected a regular directory");
    Ok(parent.open_dir(name)?)
}

fn regular_file(parent: &Dir, name: &str) -> anyhow::Result<File> {
    ensure!(parent.symlink_metadata(name)?.is_file(), "Expected a regular file");
    let file = parent.open(name)?;
    ensure!(file.metadata()?.is_file(), "Expected a regular file");
    Ok(file)
}

fn text(reader: impl Read) -> anyhow::Result<String> {
    let mut body = String::new();
    reader.take(TEXT_BYTES + 1).read_to_string(&mut body)?;
    ensure!(body.len() as u64 <= TEXT_BYTES, "Skill text exceeds 64 KiB");
    ensure!(!body.contains('\0'), "Expected a text file");
    Ok(body)
}

fn header(dir: &Dir) -> anyhow::Result<(Header, BufReader<File>)> {
    let mut reader = BufReader::new(regular_file(dir, "SKILL.md")?);
    let mut start = (&mut reader).take(HEADER_BYTES);
    let mut line = String::new();
    start.read_line(&mut line)?;
    ensure!(line.trim_start_matches('\u{feff}').trim_end() == "---", "Expected YAML front matter");
    let mut yaml = String::new();
    loop {
        line.clear();
        ensure!(start.read_line(&mut line)? != 0 && start.limit() != 0, "Unclosed or oversized YAML front matter");
        if line.trim_end() == "---" {
            break;
        }
        yaml.push_str(&line);
    }
    let mut header: Header = yaml_serde::from_str(&yaml).context("Invalid skill metadata")?;
    header.description = header.description.split_whitespace().collect::<Vec<_>>().join(" ");
    ensure!(
        (1..=1024).contains(&header.description.chars().count()) && !header.description.chars().any(char::is_control),
        "Expected a description of 1 to 1024 characters"
    );
    Ok((header, reader))
}

fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--")
        && name.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

/// A per-turn catalog. Earlier roots take precedence and conflicts are reported.
#[derive(Default)]
pub struct Skills {
    entries: BTreeMap<String, Skill>,
    warnings: Vec<String>,
}

impl Skills {
    /// Discover `home/skills` or `root/.agents/skills` (project or shared).
    /// Only pass roots that the host has permission to use. Missing directories are normal.
    pub fn load(&mut self, source: Source, root: &Path) {
        if let Err(error) = self.scan(source, root) {
            self.warnings.push(format!("{} skills: {error}", source.label()));
        }
    }

    fn scan(&mut self, source: Source, root: &Path) -> anyhow::Result<()> {
        let mut dir = match Dir::open_ambient_dir(root, cap_std::ambient_authority()) {
            Ok(dir) => dir,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let folders: &[&str] = match source {
            Source::Home => &["skills"],
            Source::Project | Source::Shared => &[".agents", "skills"],
        };
        for name in folders {
            match dir.symlink_metadata(name) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                result => ensure!(result?.is_dir(), "Expected a regular directory for {name}"),
            }
            dir = dir.open_dir(name)?;
        }
        let mut names = Vec::new();
        for (index, entry) in dir.entries()?.enumerate() {
            if index == 1024 {
                self.warnings.push("Skill directory scan limit reached".into());
                break;
            }
            let entry = entry?;
            if entry.file_type()?.is_dir()
                && let Ok(name) = entry.file_name().into_string()
                && !name.starts_with('.')
            {
                names.push(name);
            }
        }
        names.sort_unstable();
        for name in names {
            if self.entries.len() == MAX_SKILLS {
                self.warnings.push(format!("At most {MAX_SKILLS} skills are available per turn"));
                break;
            }
            if let Err(error) = self.insert(&dir, source, &name) {
                self.warnings.push(format!("{} skill {name:?}: {error}", source.label()));
            }
        }
        Ok(())
    }

    fn insert(&mut self, root: &Dir, source: Source, name: &str) -> anyhow::Result<()> {
        ensure!(valid_name(name), "Invalid skill directory name");
        if let Some(other) = self.entries.get(name) {
            bail!("Already loaded from {}", other.source.label());
        }
        let dir = directory(root, name)?;
        let (header, _) = header(&dir)?;
        ensure!(header.name == name, "Skill name must match its directory");
        self.entries.insert(name.into(), Skill { header, dir, source });
        Ok(())
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = &Skill> {
        self.entries.values()
    }

    pub fn get(&self, name: &str) -> anyhow::Result<&Skill> {
        self.entries
            .get(name)
            .with_context(|| trf!("Unknown or disabled skill {name:?}", "找不到或未啟用技能 {name:?}"))
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fixture() -> std::path::PathBuf {
        let root = crate::test_temp::path("skills");
        let dir = root.join("skills/review");
        fs::create_dir_all(dir.join("references")).unwrap();
        fs::write(dir.join("SKILL.md"), "\u{feff}---\r\nname: review\r\ndescription: >\r\n  Review\r\n  a patch\r\nlicense: MIT\r\n---\r\nCheck tests.").unwrap();
        fs::write(dir.join("references/check.md"), "List all findings.").unwrap();
        root
    }

    #[test]
    fn bounded_discovery_is_lazy_and_skips_only_broken_or_duplicate_entries() {
        let root = fixture();
        for (name, body) in [
            ("bad", "no yaml".to_owned()),
            ("wrong", "---\nname: other\ndescription: test\n---\n".into()),
            ("big", format!("---\nname: big\ndescription: {}\n---\n", "X".repeat(9000))),
            ("lazy", format!("---\nname: lazy\ndescription: test\n---\n{}", "x".repeat(65537))),
        ] {
            let dir = root.join("skills").join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("SKILL.md"), body).unwrap();
        }
        fs::create_dir_all(root.join(".agents/skills/review")).unwrap();
        let mut skills = Skills::default();
        skills.load(Source::Home, &root);
        skills.load(Source::Project, &root);
        assert_eq!(skills.warnings().len(), 4, "{:?}", skills.warnings());
        assert_eq!(skills.iter().len(), 2);
        assert!(skills.get("lazy").unwrap().instructions().is_err());
        let skill = skills.get("review").unwrap();
        assert_eq!(skill.description(), "Review a patch");
        assert_eq!(skill.source(), Source::Home);
        assert_eq!(skill.instructions().unwrap(), "Check tests.");
        fs::write(root.join("skills/review/SKILL.md"), "---\nname: new\ndescription: test\n---\nchanged").unwrap();
        assert!(skill.instructions().is_err());
    }

    #[test]
    fn support_files_are_text_inside_the_named_skill_only() {
        let root = fixture();
        let mut skills = Skills::default();
        skills.load(Source::Home, &root);
        let skill = skills.get("review").unwrap();
        assert_eq!(skill.read_file("references/check.md").unwrap(), "List all findings.");
        for path in [
            "",
            "/SKILL.md",
            "C:/test",
            "references/../SKILL.md",
            "references/.hidden",
            "scripts/..\\SKILL.md",
            "references/check.md:stream",
        ] {
            assert!(skill.read_file(path).is_err(), "{path}");
        }
        let dir = root.join("skills/review/references");
        fs::write(dir.join("raw"), [0, 1, 2]).unwrap();
        assert!(skill.read_file("references/raw").is_err());
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("skills/review/SKILL.md"), dir.join("link")).unwrap();
        #[cfg(windows)]
        if let Err(e) = std::os::windows::fs::symlink_file(root.join("skills/review/SKILL.md"), dir.join("link")) {
            if e.raw_os_error() == Some(1314) {
                return;
            }
            panic!("{e}");
        }
        assert!(skill.read_file("references/link").is_err());
    }
}
