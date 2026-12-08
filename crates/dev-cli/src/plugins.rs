//! `dev plugins`: the plugins declared in dev's config file, and their state
//! in each harness as dev-daemon knows it.

use std::ffi::OsString;
use std::io::{self, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, value};

use crate::Daemon;

pub enum Plugins {
    List {
        refresh: bool,
    },
    Add(Add),
    Remove {
        name: String,
    },
    Connect {
        name: String,
        harness: String,
        force: bool,
    },
    Forget {
        name: String,
        harness: String,
    },
}

#[derive(Default)]
pub struct Add {
    name: String,
    list: String,
    connect: String,
    statusline: Option<String>,
    statusline_interval: Option<f64>,
    statusline_env: Vec<(String, String)>,
    env: Vec<(String, String)>,
    connect_args: Vec<(String, String)>,
    harness_names: Vec<(String, String)>,
}

fn pair(option: &str, arg: Option<String>) -> Result<(String, String), String> {
    let arg = arg.ok_or_else(|| format!("{option} needs KEY=VALUE"))?;
    match arg.split_once('=') {
        Some((key, value)) if !key.is_empty() => Ok((key.to_owned(), value.to_owned())),
        _ => Err(format!("{option} needs KEY=VALUE, not {arg}")),
    }
}

fn command(option: &str, line: Option<String>) -> Result<String, String> {
    let line = line.ok_or_else(|| format!("{option} needs a command"))?;
    match dev_socket::split_command(&line) {
        Some(args) if args.first().is_some_and(|a| !a.is_empty()) => Ok(line),
        Some(_) => Err(format!("{option} needs a command")),
        None => Err(format!("{option}: unclosed quote in {line}")),
    }
}

fn seconds(option: &str, arg: Option<String>) -> Result<f64, String> {
    let arg = arg.ok_or_else(|| format!("{option} needs a number of seconds"))?;
    match arg.parse::<f64>() {
        Ok(seconds) if seconds.is_finite() && seconds > 0.0 => Ok(seconds),
        _ => Err(format!(
            "{option} needs a number of seconds above 0, not {arg}"
        )),
    }
}

fn word(arg: Option<String>, what: &str) -> Result<String, String> {
    let arg = arg.ok_or_else(|| format!("missing {what}"))?;
    let valid = !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !valid {
        return Err(format!("{what} {arg}: letters, digits, - and _ only"));
    }
    Ok(arg)
}

pub fn parse(rest: Vec<OsString>) -> Result<Plugins, String> {
    let mut args = rest.into_iter().map(|arg| {
        arg.into_string()
            .map_err(|arg| format!("argument {} is not UTF-8", arg.display()))
    });
    let mut next = || args.next().transpose();
    let what = next()?;
    let parsed = match what.as_deref() {
        None => Plugins::List { refresh: false },
        Some("-r" | "--refresh") => Plugins::List { refresh: true },
        Some("add") => {
            let mut add = Add {
                name: word(next()?, "NAME")?,
                ..Add::default()
            };
            while let Some(option) = next()? {
                match option.as_str() {
                    "--list" => add.list = command("--list", next()?)?,
                    "--connect" => add.connect = command("--connect", next()?)?,
                    "--statusline" => add.statusline = Some(command("--statusline", next()?)?),
                    "--statusline-interval" => {
                        add.statusline_interval = Some(seconds(&option, next()?)?);
                    }
                    "--statusline-env" => add.statusline_env.push(pair(&option, next()?)?),
                    "--env" => add.env.push(pair(&option, next()?)?),
                    "--connect-arg" => add.connect_args.push(pair(&option, next()?)?),
                    "--harness-name" => add.harness_names.push(pair(&option, next()?)?),
                    _ => return Err(format!("unexpected argument {option}")),
                }
            }
            if add.list.is_empty() || add.connect.is_empty() {
                return Err("plugins add needs --list and --connect".into());
            }
            if add.statusline_interval.is_some() && add.statusline.is_none() {
                return Err("--statusline-interval needs --statusline".into());
            }
            return Ok(Plugins::Add(add));
        }
        Some("remove") => Plugins::Remove {
            name: word(next()?, "NAME")?,
        },
        Some(verb @ ("connect" | "forget")) => {
            let name = word(next()?, "NAME")?;
            let harness = word(next()?, "HARNESS")?;
            if verb == "connect" {
                let force = match next()? {
                    None => false,
                    Some(flag) if flag == "--force" => true,
                    Some(extra) => return Err(format!("unexpected argument {extra}")),
                };
                Plugins::Connect {
                    name,
                    harness,
                    force,
                }
            } else {
                Plugins::Forget { name, harness }
            }
        }
        Some(other) => return Err(format!("unknown plugins command {other}")),
    };
    match next()? {
        Some(extra) => Err(format!("unexpected argument {extra}")),
        None => Ok(parsed),
    }
}

pub fn run(plugins: Plugins) -> Result<()> {
    match plugins {
        Plugins::List { refresh } => {
            let mut daemon = Daemon::connect()?;
            let mut result = daemon.request("dev/plugins", json!({ "refresh": refresh }))?;
            // The daemon answers at once while its first check runs.
            let deadline = Instant::now() + Duration::from_secs(10);
            while result["checking"] == true && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(100));
                result = daemon.request("dev/plugins", json!({}))?;
            }
            print(&result, None)
        }
        Plugins::Add(add) => {
            let name = add.name.clone();
            let path = edit(|plugins| {
                plugins.insert(&add.name, Item::Table(declaration(&add)));
                Ok(())
            })?;
            writeln!(io::stdout(), "declared {name} in {}", path.display())?;
            reread(Some(&name))
        }
        Plugins::Remove { name } => {
            let path = edit(|plugins| {
                if plugins.remove(&name).is_none() {
                    bail!("no plugin {name} is declared");
                }
                Ok(())
            })?;
            writeln!(io::stdout(), "removed {name} from {}", path.display())?;
            reread(None)
        }
        Plugins::Connect {
            name,
            harness,
            force,
        } => {
            let params =
                json!({ "plugin": name, "harness": harness, "confirm": true, "force": force });
            let result = Daemon::connect()?.request("dev/plugin/connect", params)?;
            connected(&result)
        }
        Plugins::Forget { name, harness } => {
            let params = json!({ "plugin": name, "harness": harness });
            Daemon::connect()?.request("dev/plugin/forget", params)?;
            writeln!(
                io::stdout(),
                "{name} for {harness}: the next agent of {harness} asks or tells again"
            )?;
            Ok(())
        }
    }
}

/// The table of a plugin `dev plugins add` declares.
fn declaration(add: &Add) -> Table {
    let inline = |pairs: &[(String, String)]| {
        let mut table = InlineTable::new();
        for (key, val) in pairs {
            table.insert(key, val.into());
        }
        value(table)
    };
    let mut table = Table::new();
    table["list"] = value(&add.list);
    table["connect"] = value(&add.connect);
    if let Some(statusline) = &add.statusline {
        table["statusline"] = value(statusline);
    }
    if let Some(interval) = add.statusline_interval {
        table["statusline_interval"] = if interval.fract() == 0.0 && interval < 1e15 {
            value(interval as i64)
        } else {
            value(interval)
        };
    }
    if !add.statusline_env.is_empty() {
        table["statusline_env"] = inline(&add.statusline_env);
    }
    if !add.env.is_empty() {
        table["env"] = inline(&add.env);
    }
    if !add.connect_args.is_empty() {
        let mut args = InlineTable::new();
        for (harness, arg) in &add.connect_args {
            let entry = args.entry(harness).or_insert_with(|| Array::new().into());
            if let Some(array) = entry.as_array_mut() {
                array.push(arg);
            }
        }
        table["connect_args"] = value(args);
    }
    if !add.harness_names.is_empty() {
        table["harness_names"] = inline(&add.harness_names);
    }
    table
}

/// Edits the `plugins` table of dev's config file with `change`, keeping
/// the rest of the file as it is; the file's path.
fn edit(change: impl FnOnce(&mut Table) -> Result<()>) -> Result<std::path::PathBuf> {
    let path = dev_socket::config_path()?;
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).context(format!("cannot read {}", path.display())),
    };
    let mut document: DocumentMut = text
        .parse()
        .with_context(|| format!("cannot parse {}", path.display()))?;
    let plugins = document.entry("plugins").or_insert_with(|| {
        let mut table = Table::new();
        table.set_implicit(true);
        Item::Table(table)
    });
    let Some(plugins) = plugins.as_table_mut() else {
        bail!("{}: plugins is not a table", path.display());
    };
    change(plugins)?;
    write(&path, &document.to_string())?;
    Ok(path)
}

fn write(path: &Path, text: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    let temporary = path.with_extension("toml.tmp");
    std::fs::write(&temporary, text)
        .and_then(|()| std::fs::rename(&temporary, path))
        .with_context(|| format!("cannot write {}", path.display()))
}

/// Has a running daemon read the config file again, then prints its plugins
/// (`only` alone if given).
fn reread(only: Option<&str>) -> Result<()> {
    let Ok(mut daemon) = Daemon::connect() else {
        writeln!(
            io::stdout(),
            "dev-daemon is not running: it reads the config file when it starts"
        )?;
        return Ok(());
    };
    let result = daemon.request("dev/plugins", json!({ "refresh": true }))?;
    if let Some(error) = result["error"].as_str() {
        bail!("dev-daemon cannot use the config file: {error}");
    }
    match only {
        Some(_) => print(&result, only),
        None => Ok(()),
    }
}

fn state(harness: &Value) -> String {
    let state = harness["state"]
        .as_str()
        .unwrap_or("unknown")
        .replace('_', " ");
    let mut marks = Vec::new();
    if harness["declined"] == true {
        marks.push("offer declined");
    }
    if harness["unsupported_shown"] == true && harness["state"] == "unsupported" {
        marks.push("said once");
    }
    if marks.is_empty() {
        state
    } else {
        format!("{state} ({})", marks.join(", "))
    }
}

fn print(result: &Value, only: Option<&str>) -> Result<()> {
    let mut out = io::stdout().lock();
    let config = result["config"].as_str().unwrap_or("?");
    if let Some(error) = result["error"].as_str() {
        writeln!(out, "the config file cannot be used: {error}")?;
    }
    let plugins = result["plugins"].as_array().cloned().unwrap_or_default();
    if plugins.is_empty() && only.is_none() {
        writeln!(out, "no plugins declared in {config}")?;
        return Ok(());
    }
    for plugin in plugins
        .iter()
        .filter(|p| only.is_none_or(|name| p["name"] == name))
    {
        let name = plugin["name"].as_str().unwrap_or("?");
        let statusline = plugin["statusline"]["command"]
            .as_array()
            .map(|args| {
                let args: Vec<&str> = args.iter().filter_map(Value::as_str).collect();
                format!("  (status line: {})", args.join(" "))
            })
            .unwrap_or_default();
        writeln!(out, "{name}{statusline}")?;
        if let Some(error) = plugin["error"].as_str() {
            writeln!(out, "  state unknown: {error}")?;
            continue;
        }
        let harnesses = plugin["harnesses"].as_array().cloned().unwrap_or_default();
        let width = harnesses
            .iter()
            .filter_map(|h| h["harness"].as_str())
            .map(str::len)
            .max()
            .unwrap_or(0);
        for harness in &harnesses {
            let id = harness["harness"].as_str().unwrap_or("?");
            writeln!(out, "  {id:<width$}  {}", state(harness))?;
        }
    }
    Ok(())
}

fn connected(result: &Value) -> Result<()> {
    let plugin = result["plugin"].as_str().unwrap_or("?");
    let harness = result["harness"].as_str().unwrap_or("?");
    let outcome = &result["outcome"];
    if result["ok"] != true {
        let error = outcome["error"].as_str().unwrap_or("it failed");
        let mut message = format!("cannot connect {plugin} to {harness}: {error}");
        if let Some(hint) = outcome["hint"].as_str() {
            message.push_str(&format!("\nhint: {hint}"));
        }
        bail!(message);
    }
    let mut out = io::stdout().lock();
    if result["already"] == true {
        writeln!(
            out,
            "{plugin} is connected to {harness} already: nothing ran (--force connects it again)"
        )?;
        return Ok(());
    }
    writeln!(
        out,
        "{plugin} connected to {harness}; its agents restart before their next prompt"
    )?;
    if let Some(details) = outcome.as_object() {
        for (key, detail) in details.iter().filter(|(key, _)| *key != "ok") {
            let detail = match detail {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            writeln!(out, "  {key}: {detail}")?;
        }
    }
    Ok(())
}
