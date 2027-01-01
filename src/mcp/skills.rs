//! Keep remote skills scoped to their server. No files are installed or executed.
use super::{Error, client::Service, operations::failure, trust::Secrets};
use rmcp::model::{GetSkillRequestParams, ReadResourceRequestParams, ResourceContents, Skill, SkillResources};
use std::sync::Arc;

fn invalid(reason: &str) -> Error {
    Error::Format { what: "remote skill", reason: reason.into() }
}

/// The manifests that a connection has read, by the address of their skill. A file of a skill
/// is checked against the one that is kept here.
pub(super) type Manifests = std::collections::HashMap<String, Arc<Skill>>;

pub(super) async fn get(
    service: &Service,
    uri: &str,
    secrets: &Secrets,
    refresh: bool,
    manifests: &mut Manifests,
) -> Result<Arc<Skill>, Error> {
    if !refresh && let Some(skill) = manifests.get(uri) {
        return Ok(skill.clone());
    }
    let skill = service.get_skill(GetSkillRequestParams::new(uri)).await.map_err(|e| failure(e, secrets))?.skill;
    if skill.uri != uri || skill.validate().is_err() {
        return Err(invalid("mismatched URI or invalid manifest"));
    }
    let skill = Arc::new(skill);
    manifests.insert(uri.into(), skill.clone());
    Ok(skill)
}

/// A file of a skill, as the text it is, under a line that says what was read and how far it
/// was checked.
pub(super) async fn read(service: &Service, skill: &Skill, uri: &str, secrets: &Secrets) -> Result<String, Error> {
    let resolved = url::Url::parse(&skill.uri).and_then(|root| root.join(uri)).ok();
    let uri = resolved.as_ref().map_or(uri, |url| url.as_str());
    let entry = match &skill.resources {
        SkillResources::Files(files) => Some(files.iter().find(|f| f.uri == uri).ok_or(Error::Forbidden)?),
        // A dynamic skill has no manifest. Read its entry point here and use approved
        // directory/resource operations for other files.
        SkillResources::Dynamic if uri == skill.uri => None,
        _ => return Err(Error::Forbidden),
    };
    let result = service.read_resource(ReadResourceRequestParams::new(uri)).await.map_err(|e| failure(e, secrets))?;
    let [ResourceContents::TextResourceContents { uri: returned, text, .. }] = result.contents.as_slice() else {
        return Err(invalid("expected a single text resource"));
    };
    if returned != uri {
        return Err(invalid("unexpected resource URI"));
    }
    if let Some(entry) = entry {
        entry.verify(text.as_bytes()).map_err(|_| invalid("resource size or digest mismatch"))?;
    }
    let checked = if entry.is_some() { "size and digest verified" } else { "no digest to verify" };
    Ok(format!("{uri} ({checked})\n\n{text}"))
}
