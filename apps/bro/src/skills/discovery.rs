//! Bounded discovery for the local skills CLI and thread selection.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use super::format::{Error, Result, SkillFrontmatter, parse_frontmatter};

const MAX_SKILLS: usize = 256;
const MAX_ENTRIES: usize = 4096;
const MAX_SKILL_BYTES: u64 = 256 * 1024;

fn read_skill(path: &Path) -> std::io::Result<String> {
    let mut bytes = Vec::new();
    let file = File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("SKILL.md must be a regular file"));
    }
    file.take(MAX_SKILL_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_SKILL_BYTES {
        return Err(std::io::Error::other("SKILL.md exceeds 256 KiB"));
    }
    String::from_utf8(bytes).map_err(|error| std::io::Error::other(error.to_string()))
}

/// The candidate directories searched for a `SKILL.md`, relative to a selected
/// source root. Mirrors the conventional layout used by the wider skills
/// ecosystem (root, `skills/`, `.claude/skills/`, `.agents/skills/`, `.codex/skills/`).
fn skill_search_roots(root: &Path) -> Vec<PathBuf> {
    vec![
        root.to_path_buf(),
        root.join("skills"),
        root.join(".claude").join("skills"),
        root.join(".agents").join("skills"),
        root.join(".codex").join("skills"),
    ]
}

/// Whether `candidate` resolves inside `root` without traversing a symlink
/// below that configured root.
///
/// The root itself may intentionally be a symlink selected by the operator,
/// so it is the canonical containment anchor. Every component beneath it must
/// be a real directory/file: otherwise discovery could read a `SKILL.md`
/// outside the configured workspace before the catalog has a chance to reject
/// it.
fn is_safe_skill_path(root: &Path, candidate: &Path) -> bool {
    let Ok(relative) = candidate.strip_prefix(root) else {
        return false;
    };
    let (Ok(canonical_root), Ok(canonical_candidate)) =
        (root.canonicalize(), candidate.canonicalize())
    else {
        return false;
    };
    if !canonical_candidate.starts_with(&canonical_root) {
        return false;
    }

    let mut cursor = root.to_path_buf();
    for component in relative.components() {
        let std::path::Component::Normal(segment) = component else {
            return false;
        };
        cursor.push(segment);
        let Ok(metadata) = std::fs::symlink_metadata(&cursor) else {
            return false;
        };
        if metadata.file_type().is_symlink() {
            return false;
        }
    }
    true
}

/// Keep invalid entries visible to the CLI so it can report the failure.
#[derive(Debug)]
pub(super) struct DiscoveredSkill {
    /// The directory holding the `SKILL.md`.
    pub(super) dir: PathBuf,
    /// The `SKILL.md` itself.
    skill_md: PathBuf,
    /// Its parsed frontmatter, or the error that stopped it.
    frontmatter: Result<SkillFrontmatter>,
}

impl DiscoveredSkill {
    /// The skill's name: `frontmatter.name` where it parsed, the directory name
    /// otherwise — so an unusable skill is still nameable in the message that
    /// explains why.
    pub(super) fn name(&self) -> String {
        match &self.frontmatter {
            Ok(fm) => fm.name.clone(),
            Err(_) => self
                .dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_string(),
        }
    }

    /// `frontmatter.description`, or empty when it did not parse.
    pub(super) fn description(&self) -> &str {
        match &self.frontmatter {
            Ok(fm) => fm.description.as_str(),
            Err(_) => "",
        }
    }

    /// Why this skill cannot be served, or `None` when it can.
    ///
    /// Thread selection excludes unusable skills,
    /// while `bro skills list` reports the problem alongside the directory.
    ///
    /// The rules are the Agent Skills format's: parseable frontmatter, a directory name equal to
    /// `frontmatter.name`, and a name and description inside the format's
    /// bounds.
    pub(super) fn problem(&self) -> Option<String> {
        let fm = match &self.frontmatter {
            Ok(fm) => fm,
            Err(e) => return Some(e.to_string()),
        };
        let dir_name = self.dir.file_name().and_then(|n| n.to_str());
        if dir_name != Some(fm.name.as_str()) {
            return Some(format!(
                "directory is named {:?} but frontmatter declares name {:?}; \
                 they must match",
                dir_name.unwrap_or_default(),
                fm.name
            ));
        }
        fm.validate().err().map(|error| match error {
            Error::Frontmatter(message) => message,
            other => other.to_string(),
        })
    }
}

/// Discover every `SKILL.md` reachable under `root`: a `SKILL.md` directly in
/// `root`, or one in any immediate subdirectory of the conventional skills
/// directories (`<root>`, `<root>/skills`, `<root>/.claude/skills`,
/// `<root>/.agents/skills`, `<root>/.codex/skills`).
pub(super) fn discover_bounded(root: &Path) -> Result<Vec<DiscoveredSkill>> {
    let mut found = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut push = |path: PathBuf, found: &mut Vec<DiscoveredSkill>| -> Result<()> {
        if !path.is_file() || !is_safe_skill_path(root, &path) {
            return Ok(());
        }
        // The conventional search roots overlap (e.g. `<root>/skills/SKILL.md`
        // is both a child of `<root>` and the direct file of `<root>/skills`);
        // dedup by path so a skill is never discovered twice.
        if !seen.insert(path.clone()) {
            return Ok(());
        }
        let Some(dir) = path.parent().map(Path::to_path_buf) else {
            return Ok(());
        };
        if found.len() >= MAX_SKILLS {
            return Err(Error::Io("skills discovery exceeds its entry limit".into()));
        }
        let frontmatter = match read_skill(&path) {
            Ok(content) => parse_frontmatter(&content),
            // Unreadable is a problem worth reporting, not an absence: the
            // directory has a SKILL.md and the user cannot use it.
            Err(e) => Err(Error::Io(format!("reading {}: {e}", path.display()))),
        };
        found.push(DiscoveredSkill {
            dir,
            skill_md: path,
            frontmatter,
        });
        Ok(())
    };
    let mut entries_seen = 0usize;
    for base in skill_search_roots(root) {
        if !is_safe_skill_path(root, &base) {
            continue;
        }
        // A SKILL.md directly inside this base directory.
        push(base.join("SKILL.md"), &mut found)?;
        // A SKILL.md one level down: base/<child>/SKILL.md.
        for entry in std::fs::read_dir(&base).map_err(|e| Error::Io(e.to_string()))? {
            let entry = entry.map_err(|e| Error::Io(e.to_string()))?;
            entries_seen += 1;
            if entries_seen > MAX_ENTRIES {
                return Err(Error::Io(
                    "skills discovery exceeds 4096 directory entries".into(),
                ));
            }
            push(entry.path().join("SKILL.md"), &mut found)?;
        }
    }
    found.sort_by(|a, b| a.skill_md.cmp(&b.skill_md));
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn discovers_skill_in_root() -> TestResult {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        std::fs::write(
            dir.join("SKILL.md"),
            "---\nname: root-skill\ndescription: d\n---\n",
        )?;
        let found = discover_bounded(dir)?.into_iter().next().ok_or("found")?;
        assert_eq!(found.name(), "root-skill");
        assert!(found.skill_md.ends_with("SKILL.md"));
        assert_eq!(found.dir, dir);
        Ok(())
    }

    #[test]
    fn discovers_skill_in_skills_subdir() -> TestResult {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        let nested = dir.join("skills").join("alpha");
        std::fs::create_dir_all(&nested)?;
        std::fs::write(
            nested.join("SKILL.md"),
            "---\nname: alpha\ndescription: d\n---\n",
        )?;
        let found = discover_bounded(dir)?.into_iter().next().ok_or("found")?;
        assert_eq!(found.name(), "alpha");
        Ok(())
    }

    #[test]
    fn discover_all_finds_multiple() -> TestResult {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        let skills = dir.join("skills");
        for name in ["one", "two"] {
            let nested = skills.join(name);
            std::fs::create_dir_all(&nested)?;
            std::fs::write(
                nested.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: d\n---\n"),
            )?;
        }
        let all = discover_bounded(dir)?;
        let mut names: Vec<_> = all.iter().map(DiscoveredSkill::name).collect();
        names.sort();
        assert_eq!(names, vec!["one".to_string(), "two".to_string()]);
        assert!(all.iter().all(|s| s.problem().is_none()));
        Ok(())
    }

    #[test]
    fn a_skill_with_broken_frontmatter_is_discovered_and_carries_a_problem() -> TestResult {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        let nested = dir.join(".claude").join("skills").join("broken");
        std::fs::create_dir_all(&nested)?;
        std::fs::write(nested.join("SKILL.md"), "---\nname: broken\n---\n")?;

        let found = discover_bounded(dir)?.into_iter().next().ok_or("found")?;
        assert_eq!(found.name(), "broken", "falls back to the directory name");
        assert_eq!(found.description(), "");
        assert!(
            found.problem().is_some_and(|p| p.contains("frontmatter")),
            "{:?}",
            found.problem()
        );
        Ok(())
    }

    #[test]
    fn a_directory_name_mismatch_is_a_problem_not_a_disappearance() -> TestResult {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        let nested = dir.join(".claude").join("skills").join("on-disk");
        std::fs::create_dir_all(&nested)?;
        std::fs::write(
            nested.join("SKILL.md"),
            "---\nname: in-frontmatter\ndescription: d\n---\n",
        )?;

        let found = discover_bounded(dir)?.into_iter().next().ok_or("found")?;
        assert_eq!(found.name(), "in-frontmatter");
        let problem = found.problem().ok_or("mismatch is a problem")?;
        assert!(
            problem.contains("on-disk") && problem.contains("in-frontmatter"),
            "{problem}"
        );
        Ok(())
    }

    #[test]
    fn discovery_reports_oversize_files_and_refuses_partial_inventories() -> TestResult {
        let root = tempfile::tempdir()?;
        let path = root.path();
        std::fs::write(path.join("SKILL.md"), vec![b'x'; 256 * 1024 + 1])?;
        let entries = discover_bounded(path)?;
        assert_eq!(entries.len(), 1);
        assert!(
            entries[0]
                .problem()
                .is_some_and(|msg| msg.contains("256 KiB"))
        );

        for i in 0..256 {
            let dir = path.join(format!("skill-{i}"));
            std::fs::create_dir(&dir)?;
            std::fs::write(dir.join("SKILL.md"), "invalid")?;
        }
        assert!(
            matches!(discover_bounded(path), Err(Error::Io(msg)) if msg.contains("entry limit"))
        );
        Ok(())
    }

    #[test]
    fn discover_finds_nothing_when_empty() -> TestResult {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        assert!(discover_bounded(dir)?.is_empty());
        Ok(())
    }
}
