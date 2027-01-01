//! Keep remote skills scoped to their server. No files are installed or executed.
use super::{Error, client::Service, operations::failure, trust::Secrets};
use crate::util::lock;
use rmcp::model::{GetSkillRequestParams, ReadResourceRequestParams, ResourceContents, Skill, SkillResources};
use serde_json::{Value, json};
use std::sync::Arc;

fn invalid(reason: &str) -> Error {
    Error::Format { what: "remote skill", reason: reason.into() }
}

pub(super) async fn get(service: &Service, uri: &str, secrets: &Secrets, refresh: bool) -> Result<Arc<Skill>, Error> {
    let manifests = &service.service().manifests;
    if !refresh && let Some(skill) = lock(manifests).get(uri).cloned() {
        return Ok(skill);
    }
    let skill = service.get_skill(GetSkillRequestParams::new(uri)).await.map_err(|e| failure(e, secrets))?.skill;
    if skill.uri != uri || skill.validate().is_err() {
        return Err(invalid("mismatched URI or invalid manifest"));
    }
    let skill = Arc::new(skill);
    lock(manifests).insert(uri.into(), skill.clone());
    Ok(skill)
}

pub(super) async fn read(service: &Service, skill: &Skill, uri: &str, secrets: &Secrets) -> Result<Value, Error> {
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
    if uri == skill.uri
        && !crate::skills::frontmatter::<rmcp::model::SkillFrontmatter>(text.as_bytes())
            .is_ok_and(|meta| meta == skill.frontmatter)
    {
        return Err(invalid("SKILL.md front matter differs from the manifest"));
    }
    Ok(json!({"uri":uri,"text":text,"verified":entry.is_some()}))
}
