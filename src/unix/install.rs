//! Explicit user-scope registration only. Never invoke agent hooks or modify rules.
use anyhow::{ensure, Context, Result};
use clap::{Args, ValueEnum};
use serde::{
    de::{self, MapAccess, Visitor},
    Deserialize,
};
use serde_json::{
    json,
    value::{to_raw_value, RawValue},
};
use std::{
    collections::BTreeMap,
    env, fmt, fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;
use toml_edit::{value, DocumentMut, Item, Table};

const NAME: &str = "fastsh-mac";

#[derive(Args)]
pub struct Options {
    /// Select one client explicitly.
    #[arg(long, value_enum)]
    only: Client,
    #[arg(long)]
    dry_run: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum Client {
    Codex,
    ClaudeCode,
}

impl Client {
    fn path(self) -> Result<PathBuf> {
        let home = PathBuf::from(env::var_os("HOME").context("HOME missing")?);
        let path = match self {
            Self::Codex => env::var_os("CODEX_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".codex"))
                .join("config.toml"),
            Self::ClaudeCode => env::var_os("CLAUDE_CONFIG_DIR")
                .map(PathBuf::from)
                .unwrap_or(home)
                .join(".claude.json"),
        };
        ensure!(path.is_absolute(), "client directory must be absolute");
        Ok(path)
    }
}

fn codex(input: &str, exe: &str, add: bool) -> Result<Option<String>> {
    let mut doc = input
        .parse::<DocumentMut>()
        .map_err(|_| anyhow::anyhow!("invalid Codex TOML"))?;
    if !doc.contains_key("mcp_servers") {
        if !add {
            return Ok(None);
        }
        let mut table = Table::new();
        table.set_implicit(true);
        doc["mcp_servers"] = Item::Table(table);
    }
    let servers = doc["mcp_servers"]
        .as_table_mut()
        .context("expected a standard mcp_servers table")?;
    if let Some(existing) = servers.get(NAME) {
        let matches = existing.as_table_like().is_some_and(|t| {
            t.len() == 2
                && t.get("command").and_then(Item::as_str) == Some(exe)
                && t.get("args").and_then(Item::as_array).is_some_and(|a| {
                    a.len() == 1 && a.get(0).and_then(|x| x.as_str()) == Some("mcp")
                })
        });
        ensure!(
            matches,
            "conflicting fastsh-mac registration; left unchanged"
        );
        if add {
            return Ok(None);
        }
        servers.remove(NAME);
    } else if add {
        let mut table = Table::new();
        table["command"] = value(exe);
        let mut args = toml_edit::Array::new();
        args.push("mcp");
        table["args"] = value(args);
        servers.insert(NAME, Item::Table(table));
    } else {
        return Ok(None);
    }
    Ok(Some(doc.to_string()))
}

// Keep unrelated JSON values as raw text (including large integers). Reject
// duplicate keys at each edited level instead of silently coalescing them.
#[derive(Default)]
struct Object(BTreeMap<String, Box<RawValue>>);
impl<'de> Deserialize<'de> for Object {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Unique;
        impl<'de> Visitor<'de> for Unique {
            type Value = Object;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("JSON object")
            }
            fn visit_map<M: MapAccess<'de>>(
                self,
                mut map: M,
            ) -> std::result::Result<Object, M::Error> {
                let mut obj = Object::default();
                while let Some((k, v)) = map.next_entry()? {
                    if obj.0.insert(k, v).is_some() {
                        return Err(de::Error::custom("duplicate key"));
                    }
                }
                Ok(obj)
            }
        }
        d.deserialize_map(Unique)
    }
}

fn claude(input: &str, exe: &str, add: bool) -> Result<Option<String>> {
    let Object(mut doc) = serde_json::from_str(input)?;
    let Object(mut servers) =
        serde_json::from_str(doc.get("mcpServers").map_or("{}", |s| s.get()))?;
    let expected = json!({"type":"stdio","command":exe,"args":["mcp"],"env":{}});
    if let Some(old) = servers.get(NAME) {
        let _: Object = serde_json::from_str(old.get())?;
        ensure!(
            serde_json::from_str::<serde_json::Value>(old.get())? == expected,
            "conflicting fastsh-mac registration; left unchanged"
        );
        if add {
            return Ok(None);
        }
        servers.remove(NAME);
    } else if add {
        servers.insert(NAME.into(), to_raw_value(&expected)?);
    } else {
        return Ok(None);
    }
    doc.insert("mcpServers".into(), to_raw_value(&servers)?);
    Ok(Some(serde_json::to_string_pretty(&doc)? + "\n"))
}

fn read(path: &Path) -> Result<Option<String>> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
        Ok(m) => {
            ensure!(m.is_file(), "refusing symlink or non-regular config");
            Ok(Some(fs::read_to_string(path)?))
        }
    }
}

pub fn apply(opts: Options, add: bool) -> Result<()> {
    let path = opts.only.path()?;
    let dir = path.parent().unwrap();
    let exe = env::current_exe()?;
    let exe = exe.to_str().context("executable path must be UTF-8")?;
    let original = read(&path)?;
    let edited = match opts.only {
        Client::Codex => codex(original.as_deref().unwrap_or(""), exe, add)?,
        Client::ClaudeCode => claude(original.as_deref().unwrap_or("{}"), exe, add)?,
    };
    let Some(text) = edited else {
        println!("unchanged {}", path.display());
        return Ok(());
    };
    println!(
        "{}{} {NAME} ({exe} mcp) in {}",
        if opts.dry_run { "would " } else { "" },
        if add { "register" } else { "remove" },
        path.display()
    );
    if opts.dry_run {
        return Ok(());
    }
    fs::create_dir_all(dir)?;
    let mut staged = NamedTempFile::new_in(dir)?;
    staged.write_all(text.as_bytes())?;
    staged.as_file().sync_all()?;
    if let Some(before) = &original {
        let mut backup = tempfile::Builder::new()
            .prefix(".fastsh-mac-")
            .suffix(".bak")
            .tempfile_in(dir)?;
        backup.write_all(before.as_bytes())?;
        backup.as_file().sync_all()?;
        let (_, saved) = backup.keep()?;
        println!("backup {}", saved.display());
        ensure!(
            read(&path)?.as_ref() == Some(before),
            "configuration changed during edit"
        );
        staged.persist(&path)?;
    } else {
        staged.persist_noclobber(&path)?;
    }
    Ok(())
}
