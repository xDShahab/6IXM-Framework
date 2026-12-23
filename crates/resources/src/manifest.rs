//! FiveM-style resource manifests (`fxmanifest.lua` / legacy `__resource.lua`).
//!
//! The manifest is evaluated in an empty sandboxed Lua state where only the
//! manifest DSL functions exist; arbitrary code in a manifest has no I/O or
//! globals to abuse.

use std::cell::RefCell;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use mlua::{Lua, LuaOptions, StdLib, Value as LuaValue};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Manifest {
    pub fx_version: String,
    pub games: Vec<String>,
    pub author: Option<String>,
    pub description: Option<String>,
    pub version: Option<String>,
    pub shared_scripts: Vec<String>,
    pub server_scripts: Vec<String>,
    pub client_scripts: Vec<String>,
    pub files: Vec<String>,
    pub ui_page: Option<String>,
    pub dependencies: Vec<String>,
    pub lua54: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScriptSet {
    Shared,
    Server,
    Client,
}

#[derive(Default)]
struct Builder {
    fx_version: String,
    games: Vec<String>,
    author: Option<String>,
    description: Option<String>,
    version: Option<String>,
    shared_scripts: Vec<String>,
    server_scripts: Vec<String>,
    client_scripts: Vec<String>,
    files: Vec<String>,
    ui_page: Option<String>,
    dependencies: Vec<String>,
    lua54: bool,
}

impl Manifest {
    /// Public resource assets with wildcards expanded and sorted.
    pub fn resolve_files(&self, dir: &Path) -> Result<Vec<PathBuf>, String> {
        let mut files = Vec::new();
        for raw in &self.files { files.extend(expand_scripts(dir, raw)?); }
        Ok(files)
    }

    /// Script paths for one side, with wildcards expanded and sorted.
    pub fn resolve_scripts(&self, dir: &Path, set: ScriptSet) -> Result<Vec<PathBuf>, String> {
        let list = match set {
            ScriptSet::Shared => &self.shared_scripts,
            ScriptSet::Server => &self.server_scripts,
            ScriptSet::Client => &self.client_scripts,
        };
        let mut out = Vec::new();
        for raw in list {
            out.extend(expand_scripts(dir, raw)?);
        }
        Ok(out)
    }
}

/// Returns `dir/fxmanifest.lua`, falling back to the legacy `__resource.lua`.
pub fn manifest_path(dir: &Path) -> Option<PathBuf> {
    ["fxmanifest.lua", "__resource.lua"].iter().map(|n| dir.join(n)).find(|p| p.is_file())
}

/// Reads and evaluates the manifest of a resource folder (its folder name is used by the caller).
pub fn load(dir: &Path) -> Result<Manifest, String> {
    let path = manifest_path(dir).ok_or_else(|| format!("no fxmanifest.lua in {}", dir.display()))?;
    let src = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    parse(&src).map_err(|e| format!("{}: {e}", path.display()))
}

/// Evaluates manifest source. `name` is only used in error messages.
pub fn parse(source: &str) -> Result<Manifest, String> {
    let lua = Lua::new_with(StdLib::NONE, LuaOptions::new()).map_err(|e| format!("manifest sandbox: {e}"))?;
    let builder = Rc::new(RefCell::new(Builder::default()));
    install_dsl(&lua, &builder).map_err(|e| format!("manifest DSL: {e}"))?;
    lua.load(source).set_name("@fxmanifest.lua").exec().map_err(|e| e.to_string())?;
    let b = builder.borrow();
    if b.fx_version.trim().is_empty() {
        return Err("manifest must declare fx_version".into());
    }
    Ok(Manifest {
        fx_version: b.fx_version.trim().to_string(),
        games: b.games.clone(),
        author: b.author.clone(),
        description: b.description.clone(),
        version: b.version.clone(),
        shared_scripts: b.shared_scripts.clone(),
        server_scripts: b.server_scripts.clone(),
        client_scripts: b.client_scripts.clone(),
        files: b.files.clone(),
        ui_page: b.ui_page.clone(),
        dependencies: b.dependencies.clone(),
        lua54: b.lua54,
    })
}

fn install_dsl(lua: &Lua, builder: &Rc<RefCell<Builder>>) -> mlua::Result<()> {
    let globals = lua.globals();
    type Slot = fn(&mut Builder) -> &mut Vec<String>;

    fn add_list(lua: &Lua, globals: &mlua::Table, builder: &Rc<RefCell<Builder>>, names: &[&str], slot: Slot) -> mlua::Result<()> {
        for name in names {
            let b = Rc::clone(builder);
            let f = lua.create_function(move |_, arg: LuaValue| {
                let mut guard = b.borrow_mut();
                let target = slot(&mut guard);
                match arg {
                    LuaValue::String(s) => target.push(s.to_string_lossy().to_string()),
                    LuaValue::Table(t) => {
                        for v in t.sequence_values::<String>() {
                            target.push(v?);
                        }
                    }
                    other => {
                        return Err(mlua::Error::RuntimeError(format!(
                            "manifest list must be a string or a list of strings, got {}",
                            other.type_name()
                        )))
                    }
                }
                Ok(())
            })?;
            globals.set(*name, f)?;
        }
        Ok(())
    }

    fn add_string(lua: &Lua, globals: &mlua::Table, builder: &Rc<RefCell<Builder>>, name: &str, slot: fn(&mut Builder) -> &mut Option<String>) -> mlua::Result<()> {
        let b = Rc::clone(builder);
        let f = lua.create_function(move |_, v: String| {
            *slot(&mut b.borrow_mut()) = Some(v);
            Ok(())
        })?;
        globals.set(name, f)
    }

    {
        let b = Rc::clone(builder);
        globals.set(
            "fx_version",
            lua.create_function(move |_, v: String| {
                let mut g = b.borrow_mut();
                if !g.fx_version.is_empty() {
                    return Err(mlua::Error::RuntimeError("fx_version declared twice".into()));
                }
                g.fx_version = v;
                Ok(())
            })?,
        )?;
    }
    add_list(lua, &globals, builder, &["game", "games"], |b| &mut b.games)?;
    add_string(lua, &globals, builder, "author", |b| &mut b.author)?;
    add_string(lua, &globals, builder, "description", |b| &mut b.description)?;
    add_string(lua, &globals, builder, "version", |b| &mut b.version)?;
    add_string(lua, &globals, builder, "ui_page", |b| &mut b.ui_page)?;
    add_list(lua, &globals, builder, &["shared_script", "shared_scripts"], |b| &mut b.shared_scripts)?;
    add_list(lua, &globals, builder, &["server_script", "server_scripts"], |b| &mut b.server_scripts)?;
    add_list(lua, &globals, builder, &["client_script", "client_scripts"], |b| &mut b.client_scripts)?;
    add_list(lua, &globals, builder, &["file", "files"], |b| &mut b.files)?;
    add_list(lua, &globals, builder, &["dependency", "dependencies"], |b| &mut b.dependencies)?;
    {
        let b = Rc::clone(builder);
        globals.set(
            "lua54",
            lua.create_function(move |_, v: LuaValue| {
                b.borrow_mut().lua54 = match v {
                    LuaValue::Boolean(b) => b,
                    LuaValue::String(s) => matches!(s.to_string_lossy().to_ascii_lowercase().as_str(), "yes" | "on" | "true" | "1"),
                    _ => false,
                };
                Ok(())
            })?,
        )?;
    }
    // Accepted and ignored metadata / metadata-only keys seen in the wild.
    for ignored in ["repository", "escrow_ignore", "provide", "data_file", "game_names", "use_experimental_fxv2_oal", "legacy_version"] {
        globals.set(ignored, lua.create_function(|_, _: mlua::Variadic<LuaValue>| Ok(()))?)?;
    }
    Ok(())
}

/// Joins a resource-relative path, rejecting absolute paths and `..` escapes.
pub fn safe_join(base: &Path, rel: &str) -> Result<PathBuf, String> {
    let rel = rel.replace('\\', "/");
    if rel.trim().is_empty() {
        return Err("empty path".into());
    }
    let p = Path::new(&rel);
    if p.is_absolute() {
        return Err(format!("path '{rel}' must be relative to the resource"));
    }
    let mut out = base.to_path_buf();
    for comp in p.components() {
        match comp {
            Component::Normal(c) => out.push(c),
            Component::CurDir => {}
            _ => return Err(format!("path '{rel}' escapes the resource folder")),
        }
    }
    Ok(out)
}

fn has_wildcard(s: &str) -> bool {
    s.contains('*') || s.contains('?')
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn expand_scripts(dir: &Path, raw: &str) -> Result<Vec<PathBuf>, String> {
    let rel = raw.replace('\\', "/");
    if !has_wildcard(&rel) {
        let path = safe_join(dir, &rel)?;
        if !path.is_file() {
            return Err(format!("script '{raw}' not found"));
        }
        return Ok(vec![path]);
    }
    let (parent_rel, pattern) = match rel.rsplit_once('/') {
        Some((p, f)) => (p, f),
        None => ("", rel.as_str()),
    };
    if has_wildcard(parent_rel) {
        return Err(format!("wildcards in folder names are not supported ('{raw}')"));
    }
    let parent = if parent_rel.is_empty() { dir.to_path_buf() } else { safe_join(dir, parent_rel)? };
    if !parent.is_dir() {
        return Err(format!("script folder '{parent_rel}' not found (pattern '{raw}')"));
    }
    let mut names: Vec<String> = std::fs::read_dir(&parent)
        .map_err(|e| format!("{}: {e}", parent.display()))?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_file())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| wildcard_match(pattern, n))
        .collect();
    names.sort();
    if names.is_empty() {
        return Err(format!("no scripts match '{raw}'"));
    }
    Ok(names.into_iter().map(|n| parent.join(n)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_fivem_style_manifest() {
        let m = parse(
            r#"
            fx_version 'cerulean'
            game { 'gta5', 'gta6' }
            author '6M'
            description 'Chat resource'
            version '1.0.0'
            lua54 'yes'
            shared_script 'shared/config.lua'
            server_scripts {
                'server/main.lua',
                'server/commands/*.lua',
            }
            client_script 'client/main.lua'
            ui_page 'html/index.html'
            files { 'html/index.html', 'html/app.js' }
            dependency 'core'
            this_is_a_comment_global = 5
            "#,
        )
        .unwrap();
        assert_eq!(m.fx_version, "cerulean");
        assert_eq!(m.games, vec!["gta5", "gta6"]);
        assert_eq!(m.author.as_deref(), Some("6M"));
        assert_eq!(m.version.as_deref(), Some("1.0.0"));
        assert_eq!(m.shared_scripts, vec!["shared/config.lua"]);
        assert_eq!(m.server_scripts, vec!["server/main.lua", "server/commands/*.lua"]);
        assert_eq!(m.client_scripts, vec!["client/main.lua"]);
        assert_eq!(m.ui_page.as_deref(), Some("html/index.html"));
        assert_eq!(m.files, vec!["html/index.html", "html/app.js"]);
        assert_eq!(m.dependencies, vec!["core"]);
        assert!(m.lua54);
    }

    #[test]
    fn rejects_missing_fx_version_and_bad_sandbox_use() {
        assert!(parse("author 'x'").is_err());
        // no io/os available inside the manifest sandbox
        assert!(parse("fx_version 'cerulean'\nos.execute('echo hi')").is_err());
        assert!(parse("fx_version 'cerulean'\nfile = io.open('x')").is_err());
    }

    #[test]
    fn safe_join_blocks_escapes() {
        let base = Path::new("/tmp/res");
        assert!(safe_join(base, "scripts/a.lua").is_ok());
        assert!(safe_join(base, "../secret.lua").is_err());
        assert!(safe_join(base, "/etc/passwd").is_err());
        assert!(safe_join(base, "a/../../b").is_err());
        assert_eq!(safe_join(base, "scripts\\a.lua").unwrap(), base.join("scripts/a.lua"));
    }

    #[test]
    fn wildcard_matching() {
        assert!(wildcard_match("*.lua", "main.lua"));
        assert!(!wildcard_match("*.lua", "main.txt"));
        assert!(wildcard_match("cmd_?.lua", "cmd_1.lua"));
        assert!(!wildcard_match("cmd_?.lua", "cmd_10.lua"));
        assert!(wildcard_match("*", ""));
        assert!(wildcard_match("a*b*c", "aXXbYYc"));
        assert!(!wildcard_match("a*b*c", "aXXbYY"));
    }
}
