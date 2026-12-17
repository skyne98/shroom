//! Skill discovery for plugins: folders with a SKILL.md, found on disk.
//!
//! The host scans, the plugin only ever sees the result (in its ctx, as
//! "skills"): a guest wasm module has no filesystem, so crates/ext reads
//! the directory tree and hands the catalog over. Bodies and resources
//! are read lazily through the gated shroom.read_file host function
//! (read_gated), never by the guest itself.
//!
//! A skill is a directory holding a SKILL.md with YAML-ish frontmatter
//! (name, description, disable-model-invocation), the open Agent Skills
//! format. Only that subset is parsed (no YAML dependency); a folder
//! without a usable name+description is skipped, the way a plugin that
//! fails to load is skipped: the host never fails over a skill.
//!
//! Roots, highest precedence first (first name wins):
//! * cwd/.shroom/skills and cwd/.agents/skills (project)
//! * $XDG_DATA_HOME/shroom/skills (default ~/.local/share/shroom/skills)
//! * ~/.agents/skills (user)
//!
//! The XDG dir is where a package manager (e.g. NixOS home-manager
//! xdg.dataFile) installs skills declaratively.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// One skill found on disk, as handed to plugins in their ctx.
#[derive(Clone, Debug, PartialEq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// The skill's directory (not canonicalized: it may be a symlink
    /// into a store, which is exactly how NixOS installs them).
    pub dir: PathBuf,
    /// "project" or "user".
    pub scope: &'static str,
    /// disable-model-invocation: true -- the model may not load it;
    /// only the user (a /skills <name> command) may.
    pub user_only: bool,
    /// Files under the skill dir besides SKILL.md, relative, slash-joined.
    pub resources: Vec<String>,
}

/// The largest file a plugin may read out of a skill.
pub const MAX_READ: u64 = 1024 * 1024;
/// How many frontmatter bytes are read when scanning.
const HEAD: usize = 16 * 1024;
/// Resource paths handed over per skill.
const MAX_RESOURCES: usize = 64;

/// $XDG_DATA_HOME/shroom/skills, or ~/.local/share/shroom/skills.
pub fn default_user_skills() -> PathBuf {
    match std::env::var_os("XDG_DATA_HOME") {
        Some(x) if !x.is_empty() => PathBuf::from(x).join("shroom").join("skills"),
        _ => home().join(".local/share/shroom/skills"),
    }
}

fn home() -> PathBuf {
    match std::env::var_os("HOME") {
        Some(h) if !h.is_empty() => PathBuf::from(h),
        _ => PathBuf::from("."),
    }
}

/// Skill roots for cwd, highest precedence first.
pub fn roots(cwd: &Path) -> Vec<(PathBuf, &'static str)> {
    vec![
        (cwd.join(".shroom/skills"), "project"),
        (cwd.join(".agents/skills"), "project"),
        (default_user_skills(), "user"),
        (home().join(".agents/skills"), "user"),
    ]
}

/// Every skill under roots(cwd), first name (highest precedence) wins.
pub fn catalog(cwd: &Path) -> Vec<Skill> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for (root, scope) in roots(cwd) {
        for skill in scan_root(&root, scope) {
            if seen.insert(skill.name.clone()) {
                out.push(skill);
            }
        }
    }
    out
}

/// The skill directories under the user roots (no cwd needed). The read
/// gate uses their canonical forms, so a skill installed as a symlink
/// into a store is still inside the gate.
fn user_skill_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for root in [default_user_skills(), home().join(".agents/skills")] {
        for skill in scan_root(&root, "user") {
            dirs.push(skill.dir);
        }
    }
    dirs
}

fn scan_root(root: &Path, scope: &'static str) -> Vec<Skill> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    paths.sort();
    let mut out = Vec::new();
    for dir in paths {
        if let Some(skill) = scan_skill(&dir, scope) {
            out.push(skill);
        }
    }
    out
}

fn scan_skill(dir: &Path, scope: &'static str) -> Option<Skill> {
    let file = dir.join("SKILL.md");
    let head = read_head(&file, HEAD)?;
    let (name, description, user_only) = parse_frontmatter(&head)?;
    let name = if valid_name(&name) {
        name
    } else {
        // No (usable) frontmatter name: the directory's own name, as in
        // the spec's fallback. Still needs a description to be worth
        // offering.
        let fallback = dir.file_name()?.to_string_lossy().into_owned();
        if !valid_name(&fallback) {
            return None;
        }
        fallback
    };
    Some(Skill {
        name,
        description,
        dir: dir.to_path_buf(),
        scope,
        user_only,
        resources: collect_resources(dir),
    })
}

fn read_head(path: &Path, cap: usize) -> Option<String> {
    use std::io::Read;
    let mut file = fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    file.by_ref().take(cap as u64).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// "key: value" lines between --- fences. Returns (name, description,
/// user_only); description must be non-empty or None comes back.
/// Supports folded (>) and plain continuation lines for descriptions.
pub fn parse_frontmatter(text: &str) -> Option<(String, String, bool)> {
    let mut lines = text.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    let mut name = String::new();
    let mut description = String::new();
    let mut user_only = false;
    let mut key = String::new();
    let mut folded = false;
    for line in lines {
        let trimmed = line.trim();
        if trimmed == "---" || trimmed == "..." {
            break;
        }
        let indented = line.starts_with(' ') || line.starts_with('\t');
        if indented && (folded || (key == "description" && !description.is_empty())) {
            if !trimmed.is_empty() {
                if !description.is_empty() {
                    description.push(' ');
                }
                description.push_str(trimmed);
            }
            continue;
        }
        folded = false;
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        key = k.trim().to_lowercase();
        let value = v.trim();
        match key.as_str() {
            "name" => name = unquote(value).to_string(),
            "disable-model-invocation" => {
                user_only = value.eq_ignore_ascii_case("true");
            }
            "description" => {
                if matches!(value, ">" | ">-" | ">+" | "|" | "|-" | "|+") {
                    folded = true;
                    description.clear();
                } else {
                    description = unquote(value).to_string();
                }
            }
            _ => {}
        }
    }
    let description = clip_words(&description, 512);
    if description.is_empty() {
        return None;
    }
    Some((name, description, user_only))
}

fn unquote(value: &str) -> &str {
    let value = value.trim();
    if value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')))
    {
        &value[1..value.len() - 1]
    } else {
        value
    }
}

/// One line, single spaces, at most max chars (the catalog is shown to
/// the model; a skill must not shout unbounded text into it).
fn clip_words(text: &str, max: usize) -> String {
    let mut out = String::new();
    for word in text.split_whitespace() {
        if !out.is_empty() && out.chars().count() + 1 + word.chars().count() > max {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

// "[a-z0-9]+(-[a-z0-9]+)*", at most 64 chars: the spec's name shape.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

fn collect_resources(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack: Vec<(PathBuf, String)> = vec![(dir.to_path_buf(), String::new())];
    while let Some((path, rel)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&path) else {
            continue;
        };
        let mut entries: Vec<_> = entries.filter_map(|e| e.ok()).collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let child_rel = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            let child = entry.path();
            if child.is_dir() {
                if child_rel.matches('/').count() < 3 {
                    stack.push((child, child_rel));
                }
            } else if child.is_file() && child_rel != "SKILL.md" {
                out.push(child_rel);
            }
            if out.len() >= MAX_RESOURCES {
                out.sort();
                out.truncate(MAX_RESOURCES);
                return out;
            }
        }
    }
    out.sort();
    out
}

/// A cheap fingerprint of every root's tree (paths, mtimes, sizes), for
/// caching the catalog: unchanged stamp, unchanged catalog.
pub fn stamp(roots: &[(PathBuf, &'static str)]) -> Vec<(PathBuf, u128, u64)> {
    let mut out = Vec::new();
    for (root, _) in roots {
        let mut stack: Vec<(PathBuf, usize)> = vec![(root.clone(), 0)];
        while let Some((path, depth)) = stack.pop() {
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            let nanos = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            out.push((path.clone(), nanos, meta.len()));
            if meta.is_dir() && depth < 4 {
                if let Ok(entries) = fs::read_dir(&path) {
                    for entry in entries.flatten() {
                        stack.push((entry.path(), depth + 1));
                    }
                }
            }
        }
    }
    out.sort();
    out
}

/// Read a file a plugin asked for, but only out of a skill: under the
/// user skills root (or a skill dir found there, by canonical path so
/// store symlinks count), or anywhere under a .shroom/skills or
/// .agents/skills tree (the project roots, wherever the session's cwd
/// is). Anything else, a missing file, or an oversized one is an error
/// the host function turns into an empty reply.
pub fn read_gated(path: &str, user_root: &Path) -> Result<Vec<u8>, String> {
    let canon = fs::canonicalize(path).map_err(|e| e.to_string())?;
    let meta = fs::metadata(&canon).map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("not a file".into());
    }
    if meta.len() > MAX_READ {
        return Err("too large".into());
    }
    if !allowed(&canon, user_root) {
        return Err("outside skill dirs".into());
    }
    fs::read(&canon).map_err(|e| e.to_string())
}

fn allowed(canon: &Path, user_root: &Path) -> bool {
    let roots: Vec<PathBuf> = [user_root.to_path_buf(), home().join(".agents/skills")]
        .iter()
        .filter_map(|r| fs::canonicalize(r).ok())
        .collect();
    if roots.iter().any(|r| canon.starts_with(r)) {
        return true;
    }
    // Canonical skill dirs under the user roots: a NixOS home-manager
    // skill is a symlink whose target lives in the store, outside the
    // root above but still the skill's own files.
    for dir in user_skill_dirs() {
        if let Ok(real) = fs::canonicalize(&dir) {
            if canon.starts_with(&real) {
                return true;
            }
        }
    }
    // Project roots can be anywhere (the session moved, the repo lives
    // wherever): recognize the tree by shape.
    let parts: Vec<String> = canon
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    parts
        .windows(2)
        .any(|w| (w[0] == ".shroom" || w[0] == ".agents") && w[1] == "skills")
}

/// The catalog as a JSON array string, for a plugin's ctx.
pub fn to_json(skills: &[Skill]) -> String {
    let mut out = String::from("[");
    for (i, skill) in skills.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"name\":");
        out.push_str(&json_string(&skill.name));
        out.push_str(",\"description\":");
        out.push_str(&json_string(&skill.description));
        out.push_str(",\"dir\":");
        out.push_str(&json_string(&skill.dir.to_string_lossy()));
        out.push_str(",\"scope\":");
        out.push_str(&json_string(skill.scope));
        out.push_str(",\"userOnly\":");
        out.push_str(if skill.user_only { "true" } else { "false" });
        out.push_str(",\"resources\":[");
        for (j, res) in skill.resources.iter().enumerate() {
            if j > 0 {
                out.push(',');
            }
            out.push_str(&json_string(res));
        }
        out.push_str("]}");
    }
    out.push(']');
    out
}

pub fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// One string field of a JSON object, read small: finds the key, takes
/// the string after the colon, unescaping the usual sequences. Good
/// enough for the ctx the host itself builds (and probe ctxs).
pub fn extract_string_field(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let at = json.find(&needle)? + needle.len();
    let rest = &json[at..];
    let colon = rest.find(':')?;
    let rest = rest[colon + 1..].trim_start();
    let mut chars = rest.chars();
    if chars.next()? != '"' {
        return None;
    }
    let mut out = String::new();
    let mut escaped = false;
    let mut hex: Option<String> = None;
    for ch in chars {
        if let Some(h) = &mut hex {
            h.push(ch);
            if h.len() == 4 {
                let code = u32::from_str_radix(h, 16).unwrap_or(0xfffd);
                out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                hex = None;
            }
            continue;
        }
        if escaped {
            escaped = false;
            match ch {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                '/' => out.push('/'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                'b' => out.push('\u{8}'),
                'f' => out.push('\u{c}'),
                'u' => hex = Some(String::new()),
                other => out.push(other),
            }
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '"' => return Some(out),
            c => out.push(c),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempdir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("shroom-skills-test-{}-{}", std::process::id(), tag));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_skill(root: &Path, name: &str, body: &str) {
        let dir = root.join(name);
        fs::create_dir_all(dir.join("references")).unwrap();
        fs::write(dir.join("SKILL.md"), body).unwrap();
        fs::write(dir.join("references/a.md"), "# A\n").unwrap();
    }

    #[test]
    fn catalog_scans_parses_and_lists_resources() {
        let base = tempdir("scan");
        let project = base.join("proj/.shroom/skills");
        write_skill(
            &project,
            "alpha",
            "---\nname: alpha\ndescription: Does alpha things. Use when alphaing.\n---\n# Alpha\n",
        );
        write_skill(
            &project,
            "beta",
            "---\nname: beta\ndescription: >\n  folded description\n  over two lines\ndisable-model-invocation: true\n---\n# Beta\n",
        );
        // No description: skipped, never fatal.
        write_skill(&project, "nope", "---\nname: nope\n---\n# Nope\n");
        // Scan the project root directly: the user roots are the real
        // machine's, not this test's business.
        let skills = scan_root(&project, "project");
        let names: Vec<&str> = skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["alpha", "beta"]);
        assert_eq!(skills[0].scope, "project");
        assert_eq!(skills[0].resources, ["references/a.md"]);
        assert_eq!(skills[1].description, "folded description over two lines");
        assert!(skills[1].user_only);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn project_shadows_user() {
        let base = tempdir("shadow");
        let cwd = base.join("proj");
        write_skill(
            &cwd.join(".shroom/skills"),
            "same",
            "---\nname: same\ndescription: project one\n---\n",
        );
        let mut seen = HashSet::new();
        let mut first = None;
        for (root, _scope) in roots(&cwd) {
            if root == default_user_skills() {
                continue;
            }
            for skill in scan_root(&root, "project") {
                if seen.insert(skill.name.clone()) && first.is_none() {
                    first = Some(skill.description);
                }
            }
        }
        assert_eq!(first.as_deref(), Some("project one"));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn read_gate_allows_skills_and_rejects_the_rest() {
        let base = tempdir("gate");
        let cwd = base.join("proj");
        write_skill(
            &cwd.join(".shroom/skills"),
            "alpha",
            "---\nname: alpha\ndescription: d\n---\nbody\n",
        );
        let skill_file = cwd.join(".shroom/skills/alpha/SKILL.md");
        let got = read_gated(&skill_file.to_string_lossy(), &base.join("nope")).unwrap();
        assert!(String::from_utf8_lossy(&got).contains("body"));
        // Outside any skill tree: refused, traversal included.
        let secret = base.join("secret.txt");
        fs::write(&secret, "shh").unwrap();
        assert!(read_gated(&secret.to_string_lossy(), &base.join("nope")).is_err());
        let traversal = cwd.join(".shroom/skills/alpha/../../secret.txt");
        // "../.." from alpha lands in proj/, still outside the skills tree.
        assert!(read_gated(&traversal.to_string_lossy(), &base.join("nope")).is_err());
        assert!(read_gated("/etc/hostname", &base.join("nope")).is_err());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn frontmatter_edges() {
        assert_eq!(
            parse_frontmatter("---\nname: x\ndescription: 'quoted desc'\n---\n"),
            Some(("x".into(), "quoted desc".into(), false))
        );
        assert_eq!(parse_frontmatter("# no frontmatter\n"), None);
        assert!(valid_name("a-b2"));
        assert!(!valid_name("-bad"));
        assert!(!valid_name("Has_Caps"));
        assert!(!valid_name(&"x".repeat(65)));
    }

    #[test]
    fn ctx_helpers_round_trip() {
        let json = "{\"session\":\"p#1\",\"cwd\":\"/home/fox/my proj\"}";
        assert_eq!(
            extract_string_field(json, "cwd").as_deref(),
            Some("/home/fox/my proj")
        );
        assert_eq!(extract_string_field("{}", "cwd"), None);
        assert_eq!(to_json(&[]), "[]");
    }
}
