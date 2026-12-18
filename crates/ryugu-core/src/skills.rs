//! The prompts Ryugu ships, laid out as agent skills so one copy serves
//! both as the built-in text and as what `install-skills` writes out.

pub struct Skill {
    pub name: &'static str,
    /// File name inside the skill's directory, and its content.
    pub files: &'static [(&'static str, &'static str)],
}

pub const CHIEF: &str = "ryugu-chief";
pub const CHIEF_PROMPT_FILE: &str = "chief.md";
pub const CHIEF_DIGEST_FILE: &str = "digest.md";
pub const CHIEF_PROMPT: &str = include_str!("../skills/ryugu-chief/chief.md");
pub const CHIEF_DIGEST: &str = include_str!("../skills/ryugu-chief/digest.md");
pub const COLLECT: &str = "ryugu-collect";
const COLLECT_SKILL: &str = include_str!("../skills/ryugu-collect/SKILL.md");

pub const ALL: [Skill; 2] = [
    Skill {
        name: CHIEF,
        files: &[
            ("SKILL.md", include_str!("../skills/ryugu-chief/SKILL.md")),
            (CHIEF_PROMPT_FILE, CHIEF_PROMPT),
            (CHIEF_DIGEST_FILE, CHIEF_DIGEST),
        ],
    },
    Skill {
        name: COLLECT,
        files: &[("SKILL.md", COLLECT_SKILL)],
    },
];

/// The collection skill without its front matter, for a worker whose
/// tool has no such skill installed.
#[must_use]
pub fn collect_steps() -> &'static str {
    COLLECT_SKILL
        .splitn(3, "---\n")
        .nth(2)
        .unwrap_or(COLLECT_SKILL)
        .trim()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_skill_starts_with_front_matter_naming_itself() {
        for skill in ALL {
            let (file, text) = skill.files[0];
            assert_eq!(file, "SKILL.md");
            let name = format!("---\nname: {}\ndescription: ", skill.name);
            assert!(text.starts_with(&name), "{}", skill.name);
        }
        assert!(collect_steps().starts_with("# How to report"));
        assert!(CHIEF_PROMPT.contains("{{INPUT}}"));
    }
}
