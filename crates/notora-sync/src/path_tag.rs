//! Only a dedicated Note Station tag represents a Notora subdirectory.
use std::path::{Component, Path, PathBuf};

use notora_core::{scan::is_workspace_resource_path, validate_workspace_directory_name};
use serde_json::Value;

pub(crate) const PREFIX: &str = "Notora:path/";

pub(crate) fn for_note(relative_path: &Path) -> Option<String> {
    let directory = relative_path.parent()?;
    if directory.as_os_str().is_empty() || is_workspace_resource_path(directory) {
        return None;
    }
    let components = directory
        .components()
        .map(|component| match component {
            Component::Normal(name) => valid_name(name.to_str()?),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    Some(format!("{PREFIX}{}", components.join("/")))
}

fn valid_name(name: &str) -> Option<&str> {
    (validate_workspace_directory_name(name).ok()? == name).then_some(name)
}

pub(crate) fn directory(metadata: &Value) -> Option<PathBuf> {
    let tags = crate::synology::note_tag_names(metadata)?;
    let mut paths = tags.iter().filter_map(|name| name.strip_prefix(PREFIX));
    let path = paths.next()?;
    if paths.next().is_some() {
        return None;
    }
    let directory = path.split('/').map(valid_name).collect::<Option<PathBuf>>()?;
    (!is_workspace_resource_path(&directory)).then_some(directory)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_subdirectories_round_trip_as_path_tags() {
        assert_eq!(for_note(Path::new("笔记.md")), None);
        let relative = Path::new("项目/设计 草案/笔记.md");
        let tag = for_note(relative).expect("子目录有路径标签");
        assert_eq!(tag, "Notora:path/项目/设计 草案");
        let metadata = json!({"tag": ["客户/重要", tag]});
        assert_eq!(directory(&metadata).as_deref(), relative.parent());
        assert_eq!(directory(&json!({"tag": ["客户/重要"]})), None);
    }

    #[test]
    fn unsafe_or_ambiguous_tags_do_not_select_directories() {
        for suffix in [
            "",
            "/绝对",
            ".",
            "..",
            "项目/../秘密",
            "目录//空",
            "目录/.",
            "目录/",
            "C:/外部",
            r"目录\隐藏",
            "项目/.NOTORA",
            "Note Station 资源/附件",
            "目录/NUL",
        ] {
            let metadata = json!({"tag": [format!("{PREFIX}{suffix}")]});
            assert_eq!(directory(&metadata), None, "{suffix}");
        }
        assert_eq!(directory(&json!({"tag": ["Notora:path/A", "Notora:path/B"]})), None);
    }
}
