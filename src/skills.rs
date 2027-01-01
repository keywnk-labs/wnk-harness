//! Trusted directories of Agent Skills. Hosts select the roots for each turn.
//! Discovery reads YAML metadata. Instructions and supporting text are loaded on demand.
//!
//! What a root holds is trusted as the host trusts the root. Only the model is not: a name or a
//! path that it gives is checked as text, and an open directory keeps the file it reads inside its skill.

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

    /// Read only this skill's instructions, as they are now.
    pub fn instructions(&self) -> anyhow::Result<String> {
        let (_, reader) = header(&self.dir)?;
        let body = text(reader)?;
        ensure!(!body.trim().is_empty(), "Empty skill instructions");
        Ok(body)
    }

    /// Read a bounded UTF-8 resource. Scripts are returned as text and never launched.
    pub fn read_file(&self, path: &str) -> anyhow::Result<String> {
        let parts: Vec<_> = path.split('/').collect();
        ensure!(
            parts.len() > 1 && matches!(parts[0], "references" | "assets" | "scripts"),
            "Use references/, assets/ or scripts/ inside the skill"
        );
        // A backslash or a colon makes a name a path of its own on Windows.
        ensure!(
            parts.iter().all(|p| !p.is_empty() && !p.starts_with('.') && !p.contains(['\\', ':'])),
            "Invalid skill file path"
        );
        text(self.dir.open(path)?)
    }
}

fn text(reader: impl Read) -> anyhow::Result<String> {
    let mut body = String::new();
    reader.take(TEXT_BYTES + 1).read_to_string(&mut body)?;
    ensure!(body.len() as u64 <= TEXT_BYTES, "Skill text exceeds 64 KiB");
    ensure!(!body.contains('\0'), "Expected a text file");
    Ok(body)
}

fn header(dir: &Dir) -> anyhow::Result<(Header, BufReader<File>)> {
    let mut reader = BufReader::new(dir.open("SKILL.md")?);
    let mut header: Header = frontmatter(&mut reader)?;
    header.description = header.description.split_whitespace().collect::<Vec<_>>().join(" ");
    ensure!((1..=1024).contains(&header.description.chars().count()), "Expected a description of 1 to 1024 characters");
    Ok((header, reader))
}

pub(crate) fn frontmatter<T: serde::de::DeserializeOwned>(reader: impl BufRead) -> anyhow::Result<T> {
    let mut start = reader.take(HEADER_BYTES);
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
    yaml_serde::from_str(&yaml).context("Invalid skill metadata")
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
        let folder = match source {
            Source::Home => root.join("skills"),
            Source::Project | Source::Shared => root.join(".agents/skills"),
        };
        let dir = match Dir::open_ambient_dir(folder, cap_std::ambient_authority()) {
            Ok(dir) => dir,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let mut names = Vec::new();
        for entry in dir.entries()? {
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
        let dir = root.open_dir(name)?;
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
        // What is read is the file as it is now.
        fs::write(root.join("skills/review/SKILL.md"), "---\nname: review\ndescription: test\n---\nchanged").unwrap();
        assert_eq!(skill.instructions().unwrap(), "changed");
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
