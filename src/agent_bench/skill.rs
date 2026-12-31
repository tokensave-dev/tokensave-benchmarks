//! The TokenSave skill under test, delivered as a plugin that holds nothing else.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::PilotResult;

/// Name of the plugin that the runner builds. Claude Code puts it before the
/// name of each skill in the plugin.
const PLUGIN: &str = "tokensave";
/// Start of the qualified name of every skill under test.
pub(super) const SKILL_PREFIX: &str = "tokensave:";

pub(super) struct Skill {
    name: String,
    text: String,
}

impl Skill {
    pub(super) fn read(path: &Path) -> PilotResult<Self> {
        let text = fs::read_to_string(path)
            .map_err(|error| format!("cannot read skill file {}: {error}", path.display()))?;
        Self::parse(text).map_err(|error| format!("{}: {error}", path.display()).into())
    }

    fn parse(text: String) -> Result<Self, &'static str> {
        let (header, _) = split_header(&text).ok_or("the skill has no front matter")?;
        let field = |key: &str| {
            header
                .lines()
                .find_map(|line| line.strip_prefix(key)?.strip_prefix(':'))
                .map(str::trim)
                .filter(|value| !value.is_empty())
        };
        // Claude Code offers a skill to the model by its description.
        field("description").ok_or("the skill has no description")?;
        let name = field("name").ok_or("the skill has no name")?.to_owned();
        // The name becomes a directory name.
        if !name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        {
            return Err("a skill name may hold only lowercase letters, digits and hyphens");
        }
        Ok(Self { name, text })
    }

    /// Writes a plugin with this skill and no hooks, servers or commands.
    pub(super) fn write_plugin(&self, root: &Path) -> io::Result<PathBuf> {
        let plugin = root.join("plugin");
        let skill = plugin.join("skills").join(&self.name);
        fs::create_dir_all(&skill)?;
        fs::create_dir_all(plugin.join(".claude-plugin"))?;
        let manifest =
            json!({"name": PLUGIN, "version": "0.0.0", "description": "Skill under test"});
        fs::write(
            plugin.join(".claude-plugin/plugin.json"),
            manifest.to_string(),
        )?;
        fs::write(skill.join("SKILL.md"), &self.text)?;
        Ok(plugin)
    }

    pub(super) fn manifest(&self) -> Value {
        let body = split_header(&self.text).map_or("", |(_, body)| body);
        json!({
            "source": "--skill", "delivery": "--plugin-dir", "name": self.name,
            "bytes": self.text.len(), "body_bytes": body.len(),
            "sha256": hex::encode(Sha256::digest(&self.text)),
            // A skill that names the tools cannot be tested without them.
            "names_tokensave_tools": body.contains("tokensave_"),
        })
    }
}

/// Splits a skill into its YAML header and its body.
fn split_header(text: &str) -> Option<(&str, &str)> {
    text.strip_prefix("---\n")?.split_once("\n---\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "---\nname: code-exploration\ndescription: Explore code.\n---\n\
                        Start with `tokensave_context`.\n";

    #[test]
    fn plugin_holds_only_the_skill() {
        let skill = Skill::parse(TEXT.into()).unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let plugin = skill.write_plugin(root.path()).unwrap();
        let written = plugin.join("skills/code-exploration/SKILL.md");
        assert_eq!(fs::read_to_string(written).unwrap(), TEXT);
        let mut entries: Vec<_> = fs::read_dir(&plugin)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        entries.sort();
        assert_eq!(entries, [".claude-plugin", "skills"]);
        let manifest = skill.manifest();
        assert_eq!(manifest["name"], "code-exploration");
        assert_eq!(manifest["names_tokensave_tools"], true);
        assert_eq!(manifest["body_bytes"], 32);
    }

    #[test]
    fn invalid_skills_are_rejected() {
        for text in [
            "no header",
            "---\nname: a\n---\nbody",
            "---\ndescription: d\n---\nbody",
            "---\nname: ../a\ndescription: d\n---\nbody",
        ] {
            assert!(Skill::parse(text.into()).is_err(), "{text}");
        }
    }
}
