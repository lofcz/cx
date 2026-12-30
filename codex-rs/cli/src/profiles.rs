//! Manage configuration profiles: the `NAME.config.toml` files in CODEX_HOME that
//! `--profile NAME` layers over `config.toml`.
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Subcommand};
use codex_config::config_toml::ConfigToml;
use codex_core::config::{find_codex_home, resolve_profile_v2_config_path, validate_client_config};
use codex_model_provider_info::built_in_model_providers;
use codex_utils_absolute_path::AbsolutePathBufGuard;
use codex_utils_cli::ProfileV2Name;
use serde::Serialize;
use toml_edit::{DocumentMut, Item, Key, Table, TableLike, Value};

const SUFFIX: &str = ".config.toml";
const REDACTED: &str = "<redacted>";
/// Settings offered by the interactive form, in order.
const FIELDS: [(&str, &str); 5] = [
    ("Model", "model"),
    ("Provider", "model_provider"),
    ("Reasoning effort", "model_reasoning_effort"),
    ("Context window", "model_context_window"),
    ("Model catalog JSON", "model_catalog_json"),
];

#[derive(Debug, Args)]
pub(super) struct Profiles {
    #[command(subcommand)]
    action: Option<Action>,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// List profiles with their model, provider and reasoning effort.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Print one profile with secret values redacted.
    Show {
        name: ProfileV2Name,
        #[arg(long)]
        json: bool,
    },
    /// Create a profile. Prompts for settings when none are given in a terminal.
    #[command(visible_alias = "add")]
    Create {
        name: Option<ProfileV2Name>,
        /// Start from a copy of an existing profile.
        #[arg(long, value_name = "PROFILE")]
        from: Option<ProfileV2Name>,
        #[command(flatten)]
        settings: Settings,
    },
    /// Change or rename a profile. Prompts for settings when none are given in a terminal.
    #[command(visible_alias = "update")]
    Edit {
        name: Option<ProfileV2Name>,
        #[command(flatten)]
        settings: Settings,
        /// Remove a setting by dotted key. Can be repeated.
        #[arg(long, value_name = "KEY")]
        unset: Vec<String>,
        /// Give the profile a new name.
        #[arg(long, value_name = "NEW_NAME")]
        rename: Option<ProfileV2Name>,
        /// Open the profile in $VISUAL or $EDITOR and save it once it is valid.
        #[arg(long, conflicts_with_all = ["unset", "rename", "model", "provider", "effort", "context_window", "catalog", "set"])]
        editor: bool,
    },
    /// Delete profiles. Asks for confirmation unless --yes is given.
    #[command(visible_aliases = ["remove", "rm"])]
    Delete {
        names: Vec<ProfileV2Name>,
        /// Delete without asking. Required outside a terminal.
        #[arg(long, short = 'y')]
        yes: bool,
    },
}

#[derive(Debug, Args)]
struct Settings {
    /// Model slug.
    #[arg(long, short = 'm')]
    model: Option<String>,
    /// Model provider ID.
    #[arg(long)]
    provider: Option<String>,
    /// Reasoning effort.
    #[arg(long)]
    effort: Option<String>,
    /// Context window in tokens.
    #[arg(long, value_name = "TOKENS", value_parser = clap::value_parser!(i64).range(1..))]
    context_window: Option<i64>,
    /// Model catalog JSON file.
    #[arg(long, value_name = "FILE")]
    catalog: Option<PathBuf>,
    /// Set any configuration key. The value is TOML, or a plain string if it does not parse.
    #[arg(long, value_name = "KEY=VALUE")]
    set: Vec<String>,
}

#[derive(Default)]
struct Changes {
    set: Vec<(String, Value)>,
    unset: Vec<String>,
}

impl Changes {
    fn is_empty(&self) -> bool {
        self.set.is_empty() && self.unset.is_empty()
    }

    fn from_settings(settings: Settings, unset: Vec<String>) -> Result<Self> {
        let mut set = Vec::new();
        for (key, value) in [
            ("model", settings.model),
            ("model_provider", settings.provider),
            ("model_reasoning_effort", settings.effort),
        ] {
            if let Some(value) = value {
                set.push((key.to_string(), value.into()));
            }
        }
        if let Some(tokens) = settings.context_window {
            set.push(("model_context_window".to_string(), tokens.into()));
        }
        if let Some(path) = settings.catalog {
            set.push(("model_catalog_json".to_string(), absolute(&path)?.into()));
        }
        for setting in &settings.set {
            set.push(parse_setting(setting)?);
        }
        Ok(Self { set, unset })
    }

    /// Apply to a document, keeping its comments and layout.
    fn apply(&self, text: &str) -> Result<String> {
        let mut doc = text.parse::<DocumentMut>().map_err(|err| {
            anyhow::anyhow!("Invalid TOML: {}. Repair it with --editor", err.message())
        })?;
        for key in &self.unset {
            unset(&mut doc, key)?;
        }
        for (key, value) in &self.set {
            set(&mut doc, key, value.clone())?;
        }
        Ok(doc.to_string())
    }
}

fn absolute(path: &Path) -> Result<String> {
    std::path::absolute(path)?
        .into_os_string()
        .into_string()
        .map_err(|_| anyhow::anyhow!("Path is not valid UTF-8"))
}

fn parse_setting(setting: &str) -> Result<(String, Value)> {
    let (key, value) = setting.split_once('=').context("Use KEY=VALUE")?;
    let value = value.trim();
    Ok((
        key.trim().to_string(),
        value.parse().unwrap_or_else(|_| value.into()),
    ))
}

fn parse_key(key: &str) -> Result<Vec<Key>> {
    Key::parse(key).map_err(|_| anyhow::anyhow!("Invalid setting key {key}"))
}

fn set(doc: &mut DocumentMut, key: &str, mut value: Value) -> Result<()> {
    let path = parse_key(key)?;
    let (last, parents) = path.split_last().context("Empty setting key")?;
    let mut table: &mut dyn TableLike = doc.as_table_mut();
    for parent in parents {
        table = table
            .entry(parent.get())
            .or_insert_with(|| {
                let mut table = Table::new();
                table.set_implicit(true);
                Item::Table(table)
            })
            .as_table_like_mut()
            .with_context(|| format!("{} in {key} is not a table", parent.get()))?;
    }
    match table.get_mut(last.get()) {
        Some(Item::Value(existing)) => {
            existing.decor().clone_into(value.decor_mut());
            *existing = value;
        }
        Some(_) => bail!("{key} is a table. Set the keys inside it"),
        None => {
            table.insert(last.get(), Item::Value(value));
        }
    }
    Ok(())
}

fn unset(doc: &mut DocumentMut, key: &str) -> Result<()> {
    let path = parse_key(key)?;
    let (last, parents) = path.split_last().context("Empty setting key")?;
    let mut table: Option<&mut dyn TableLike> = Some(doc.as_table_mut());
    for parent in parents {
        table = table
            .and_then(|table| table.get_mut(parent.get()))
            .and_then(Item::as_table_like_mut);
    }
    ensure!(
        table.and_then(|table| table.remove(last.get())).is_some(),
        "{key} is not set in this profile"
    );
    Ok(())
}

#[derive(Debug, Serialize)]
struct Summary {
    name: String,
    path: PathBuf,
    model: Option<String>,
    model_provider: Option<String>,
    model_reasoning_effort: Option<String>,
    error: Option<String>,
}

struct Store {
    home: PathBuf,
}

impl Store {
    fn path(&self, name: &ProfileV2Name) -> PathBuf {
        resolve_profile_v2_config_path(&self.home, name).to_path_buf()
    }

    fn names(&self) -> Result<Vec<ProfileV2Name>> {
        let mut names = BTreeSet::new();
        for entry in fs::read_dir(&self.home)? {
            let entry = entry?;
            if let Some(name) = entry
                .file_name()
                .to_str()
                .and_then(|file| file.strip_suffix(SUFFIX))
                && name.parse::<ProfileV2Name>().is_ok()
                && entry.path().is_file()
            {
                names.insert(name.to_string());
            }
        }
        names
            .iter()
            .map(|name| Ok(name.parse::<ProfileV2Name>()?))
            .collect()
    }

    fn read(&self, name: &ProfileV2Name) -> Result<String> {
        match fs::read_to_string(self.path(name)) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                bail!("Unknown profile {name}. Run cx profiles list to see them")
            }
            text => text.with_context(|| format!("Cannot read profile {name}")),
        }
    }

    fn summary(&self, name: &ProfileV2Name) -> Summary {
        let parsed = self.read(name).and_then(|text| parse(&text));
        let field = |key| parsed.as_ref().ok().and_then(|table| string(table, key));
        Summary {
            name: name.to_string(),
            path: self.path(name),
            model: field("model"),
            model_provider: field("model_provider"),
            model_reasoning_effort: field("model_reasoning_effort"),
            error: parsed.as_ref().err().map(|err| format!("{err:#}")),
        }
    }

    fn summaries(&self) -> Result<Vec<Summary>> {
        Ok(self
            .names()?
            .iter()
            .map(|name| self.summary(name))
            .collect())
    }

    /// Reject text that cx could not load as a profile.
    fn validate(&self, text: &str) -> Result<()> {
        let _guard = AbsolutePathBufGuard::new(&self.home);
        let config: ConfigToml = toml::from_str(text).map_err(|err| describe(text, &err))?;
        validate_client_config(&config)?;
        Ok(())
    }

    /// Point out settings that load but probably do not work.
    fn warn(&self, text: &str) {
        let Ok(profile) = parse(text) else { return };
        let base = fs::read_to_string(self.home.join("config.toml"))
            .ok()
            .and_then(|text| parse(&text).ok())
            .unwrap_or_default();
        let effective = |key| string(&profile, key).or_else(|| string(&base, key));
        if let Some(provider) = effective("model_provider")
            && !built_in_model_providers(/*openai_base_url*/ None).contains_key(&provider)
            && ![&profile, &base].into_iter().any(|table| {
                table
                    .get("model_providers")
                    .is_some_and(|providers| providers.get(&provider).is_some())
            })
        {
            eprintln!(
                "Warning: provider {provider} is not defined. Set model_providers.{provider} or copy a profile that has it with --from."
            );
        }
        if let Some(model) = effective("model")
            && let Some(catalog) = effective("model_catalog_json")
        {
            let models = fs::read(self.home.join(&catalog))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
            match models.as_ref().and_then(|json| json["models"].as_array()) {
                Some(models) if models.iter().any(|entry| entry["slug"] == model.as_str()) => (),
                Some(_) => eprintln!("Warning: model {model} has no entry in {catalog}."),
                None => eprintln!("Warning: cannot read a model catalog from {catalog}."),
            }
        }
    }

    fn write_temp(&self, dir: &Path, text: &str) -> Result<tempfile::NamedTempFile> {
        let mut tmp = tempfile::Builder::new()
            .prefix(".cx-profile-")
            .suffix(".toml")
            .tempfile_in(dir)?;
        tmp.write_all(text.as_bytes())?;
        tmp.as_file().sync_all()?;
        Ok(tmp)
    }

    fn create(&self, name: &ProfileV2Name, text: &str) -> Result<()> {
        self.validate(text)?;
        let path = self.path(name);
        self.write_temp(&self.home, text)?
            .persist_noclobber(&path)
            .map_err(|err| match err.error.kind() {
                io::ErrorKind::AlreadyExists => already_exists(name),
                _ => err.error.into(),
            })?;
        self.warn(text);
        println!(
            "Created profile {name} at {}. Start it with cx -p {name}",
            path.display()
        );
        Ok(())
    }

    /// Replace a profile, unless it changed since `before` was read.
    fn update(&self, name: &ProfileV2Name, before: &str, text: &str) -> Result<()> {
        self.validate(text)?;
        if text == before {
            println!("Profile {name} is unchanged");
            return Ok(());
        }
        // Write through symlinks, which people use to keep profiles with their dotfiles.
        let path = self.path(name).canonicalize()?;
        let dir = path.parent().context("Profile has no parent directory")?;
        let tmp = self.write_temp(dir, text)?;
        fs::set_permissions(tmp.path(), fs::metadata(&path)?.permissions())?;
        ensure!(
            fs::read_to_string(&path)? == before,
            "Profile {name} changed while it was being edited. Nothing was saved"
        );
        tmp.persist(&path)?;
        self.warn(text);
        println!("Updated profile {name}");
        Ok(())
    }

    fn ensure_free(&self, name: &ProfileV2Name) -> Result<()> {
        // A dangling symlink also occupies the name.
        if self.path(name).symlink_metadata().is_ok() {
            return Err(already_exists(name));
        }
        Ok(())
    }

    fn rename(&self, from: &ProfileV2Name, to: &ProfileV2Name) -> Result<()> {
        self.ensure_free(to)?;
        fs::rename(self.path(from), self.path(to))?;
        println!("Renamed profile {from} to {to}");
        Ok(())
    }

    fn delete(&self, name: &ProfileV2Name) -> Result<()> {
        fs::remove_file(self.path(name))
            .with_context(|| format!("Cannot delete profile {name}"))?;
        println!("Deleted profile {name}");
        Ok(())
    }

    fn edit_in_editor(&self, name: &ProfileV2Name, prompt: &mut Prompt<'_>) -> Result<()> {
        let editor = ["VISUAL", "EDITOR"]
            .into_iter()
            .filter_map(|key| std::env::var(key).ok())
            .find(|value| !value.trim().is_empty())
            .context("Set $VISUAL or $EDITOR to use --editor")?;
        let mut words = editor.split_whitespace();
        let program = words.next().context("Empty editor command")?;
        let args = words.collect::<Vec<_>>();
        let before = self.read(name)?;
        let tmp = self.write_temp(&self.home, &before)?;
        loop {
            let status = Command::new(program)
                .args(&args)
                .arg(tmp.path())
                .status()
                .with_context(|| format!("Cannot start {program}"))?;
            ensure!(status.success(), "Editor failed. Nothing was saved");
            // Editors may replace the file, so read it by path.
            let text = fs::read_to_string(tmp.path())?;
            match self.validate(&text) {
                Ok(()) => return self.update(name, &before, &text),
                Err(err) if prompt.interactive => {
                    eprintln!("{err:#}");
                    ensure!(
                        prompt.confirm("Edit again?")?,
                        "Cancelled. Nothing was saved"
                    );
                }
                Err(err) => return Err(err.context("Nothing was saved")),
            }
        }
    }
}

fn already_exists(name: &ProfileV2Name) -> anyhow::Error {
    anyhow::anyhow!("Profile {name} already exists")
}

fn parse(text: &str) -> Result<toml::Table> {
    toml::from_str(text).map_err(|err| describe(text, &err))
}

/// Omit the source excerpt that TOML errors normally show, since it can hold a secret.
fn describe(text: &str, err: &toml::de::Error) -> anyhow::Error {
    let line = err
        .span()
        .and_then(|span| text.get(..span.start))
        .map_or(1, |before| before.matches('\n').count() + 1);
    anyhow::anyhow!("Invalid profile, line {line}: {}", err.message())
}

fn string(table: &toml::Table, key: &str) -> Option<String> {
    match table.get(key)? {
        toml::Value::String(value) => Some(value.clone()),
        value => Some(value.to_string()),
    }
}

/// Whether a key holds the names of environment variables rather than their values.
fn names_variables(key: &str) -> bool {
    key.starts_with("env_") || key.ends_with("env_var") || key.ends_with("env_vars")
}

fn is_secret(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    matches!(
        key.as_str(),
        "env" | "set" | "http_headers" | "query_params"
    ) || key.ends_with("key")
        || ["token", "secret", "password", "authorization", "bearer"]
            .iter()
            .any(|word| key.contains(word))
}

fn redact(value: &mut toml::Value, secret: bool) {
    match value {
        toml::Value::String(text) if secret => *text = REDACTED.to_string(),
        toml::Value::Array(items) => items.iter_mut().for_each(|item| redact(item, secret)),
        toml::Value::Table(table) => {
            for (key, value) in table.iter_mut() {
                if !names_variables(key) {
                    redact(value, secret || is_secret(key));
                }
            }
        }
        _ => (),
    }
}

struct Prompt<'a> {
    input: &'a mut dyn BufRead,
    interactive: bool,
}

impl Prompt<'_> {
    fn ask(&mut self, question: &str) -> Result<String> {
        print!("{question}: ");
        io::stdout().flush()?;
        let mut line = String::new();
        if self.input.read_line(&mut line)? == 0 {
            println!();
            bail!("Cancelled");
        }
        Ok(line.trim().to_string())
    }

    fn confirm(&mut self, question: &str) -> Result<bool> {
        let answer = self.ask(&format!("{question} [y/N]"))?;
        Ok(matches!(answer.to_ascii_lowercase().as_str(), "y" | "yes"))
    }

    fn name(&mut self, question: &str) -> Result<ProfileV2Name> {
        Ok(self.ask(question)?.parse::<ProfileV2Name>()?)
    }

    /// Ask for each common setting, then for any others.
    fn changes(&mut self, current: &str) -> Result<Changes> {
        let current = parse(current)?;
        let mut changes = Changes::default();
        println!("Press Enter to keep a value, or enter - to clear it.");
        for (label, key) in FIELDS {
            let existing = string(&current, key);
            let shown = existing.as_deref().unwrap_or("not set");
            let answer = self.ask(&format!("{label} [{shown}]"))?;
            match answer.as_str() {
                "" => (),
                "-" if existing.is_some() => changes.unset.push(key.to_string()),
                "-" => (),
                answer => {
                    let value = match key {
                        "model_context_window" => answer
                            .parse::<i64>()
                            .ok()
                            .filter(|tokens| *tokens > 0)
                            .context("Context window must be a positive number of tokens")?
                            .into(),
                        "model_catalog_json" => absolute(Path::new(answer))?.into(),
                        _ => answer.into(),
                    };
                    changes.set.push((key.to_string(), value));
                }
            }
        }
        loop {
            let answer = self.ask("Another setting as KEY=VALUE [done]")?;
            if answer.is_empty() {
                return Ok(changes);
            }
            match parse_setting(&answer) {
                Ok(setting) => changes.set.push(setting),
                Err(err) => println!("{err:#}"),
            }
        }
    }
}

fn print_rows(rows: &[Summary], numbered: bool) {
    if rows.is_empty() {
        println!("No profiles. Create one with cx profiles create NAME");
        return;
    }
    let width = |cells: &mut dyn Iterator<Item = usize>| cells.max().unwrap_or(0);
    let name_width = width(&mut rows.iter().map(|row| row.name.len()));
    let model_width = width(
        &mut rows
            .iter()
            .map(|row| row.model.as_deref().unwrap_or("-").len()),
    );
    for (index, row) in rows.iter().enumerate() {
        if numbered {
            print!("{:>3}  ", index + 1);
        }
        if let Some(error) = &row.error {
            println!("{:name_width$}  {error}", row.name);
        } else {
            println!(
                "{:name_width$}  {:model_width$}  {}  {}",
                row.name,
                row.model.as_deref().unwrap_or("-"),
                row.model_provider.as_deref().unwrap_or("-"),
                row.model_reasoning_effort.as_deref().unwrap_or("-"),
            );
        }
    }
}

pub(super) fn run(profiles: Profiles) -> Result<()> {
    let store = Store {
        home: find_codex_home()?.to_path_buf(),
    };
    let mut input = io::stdin().lock();
    let mut prompt = Prompt {
        input: &mut input,
        interactive: io::stdin().is_terminal() && io::stdout().is_terminal(),
    };
    match profiles.action {
        None if prompt.interactive => menu(&store, &mut prompt),
        None => execute(&store, &mut prompt, Action::List { json: false }),
        Some(action) => execute(&store, &mut prompt, action),
    }
}

fn execute(store: &Store, prompt: &mut Prompt<'_>, action: Action) -> Result<()> {
    match action {
        Action::List { json } => {
            let rows = store.summaries()?;
            if json {
                println!("{}", serde_json::to_string(&rows)?);
            } else {
                print_rows(&rows, /*numbered*/ false);
            }
        }
        Action::Show { name, json } => {
            let mut config = toml::Value::Table(parse(&store.read(&name)?)?);
            redact(&mut config, /*secret*/ false);
            if json {
                let path = store.path(&name);
                let name = name.as_str();
                println!(
                    "{}",
                    serde_json::json!({"name": name, "path": path, "config": config})
                );
            } else {
                println!("# {}", store.path(&name).display());
                print!("{}", toml::to_string_pretty(&config)?);
            }
        }
        Action::Create {
            name,
            from,
            settings,
        } => {
            let mut changes = Changes::from_settings(settings, Vec::new())?;
            let ask = changes.is_empty() && from.is_none();
            ensure!(
                prompt.interactive || (name.is_some() && !ask),
                "Outside a terminal, pass a name and at least one setting or --from PROFILE"
            );
            let name = match name {
                Some(name) => name,
                None => prompt.name("New profile name")?,
            };
            store.ensure_free(&name)?;
            let from = if ask && !store.names()?.is_empty() {
                match prompt.ask("Copy from profile [none]")?.as_str() {
                    "" => None,
                    source => Some(source.parse::<ProfileV2Name>()?),
                }
            } else {
                from
            };
            let base = from
                .map(|from| store.read(&from))
                .transpose()?
                .unwrap_or_default();
            if ask {
                changes = prompt.changes(&base)?;
            }
            store.create(&name, &changes.apply(&base)?)?;
        }
        Action::Edit {
            name,
            settings,
            unset,
            rename,
            editor,
        } => {
            let mut changes = Changes::from_settings(settings, unset)?;
            let ask = changes.is_empty() && rename.is_none() && !editor;
            ensure!(
                prompt.interactive || (name.is_some() && !ask),
                "Outside a terminal, pass a name and at least one change"
            );
            let name = match name {
                Some(name) => name,
                None => {
                    print_rows(&store.summaries()?, /*numbered*/ false);
                    prompt.name("Profile to edit")?
                }
            };
            if editor {
                return store.edit_in_editor(&name, prompt);
            }
            let before = store.read(&name)?;
            if let Some(new_name) = &rename {
                store.ensure_free(new_name)?;
            }
            if ask {
                changes = prompt.changes(&before)?;
            }
            if ask || !changes.is_empty() {
                store.update(&name, &before, &changes.apply(&before)?)?;
            }
            if let Some(new_name) = rename {
                store.rename(&name, &new_name)?;
            }
        }
        Action::Delete { mut names, yes } => {
            ensure!(
                prompt.interactive || (yes && !names.is_empty()),
                "Outside a terminal, pass the profile names and --yes"
            );
            if names.is_empty() {
                print_rows(&store.summaries()?, /*numbered*/ false);
                names.push(prompt.name("Profile to delete")?);
            }
            let mut seen = BTreeSet::new();
            names.retain(|name| seen.insert(name.to_string()));
            // Check every name first so a typo does not leave the deletion half done.
            for name in &names {
                ensure!(
                    store.path(name).symlink_metadata().is_ok(),
                    "Unknown profile {name}. Nothing was deleted"
                );
            }
            for name in &names {
                if yes || prompt.confirm(&format!("Delete profile {name}?"))? {
                    store.delete(name)?;
                } else {
                    println!("Kept profile {name}");
                }
            }
        }
    }
    Ok(())
}

fn menu(store: &Store, prompt: &mut Prompt<'_>) -> Result<()> {
    loop {
        let rows = store.summaries()?;
        print_rows(&rows, /*numbered*/ true);
        let line = prompt.ask(
            "new, or show/edit/editor/copy/rename/delete followed by a name or number (Enter to quit)",
        )?;
        let words = line.split_whitespace().collect::<Vec<_>>();
        if matches!(words.as_slice(), [] | ["q" | "quit" | "exit"]) {
            return Ok(());
        }
        if let Err(err) = menu_action(store, prompt, &rows, &words) {
            println!("{err:#}");
        }
        println!();
    }
}

fn menu_action(
    store: &Store,
    prompt: &mut Prompt<'_>,
    rows: &[Summary],
    words: &[&str],
) -> Result<()> {
    if let ["new" | "create" | "add"] = words {
        let name = prompt.name("New profile name")?;
        return menu_create(store, prompt, &name, "");
    }
    let [action, target] = words else {
        bail!("Enter an action and one profile, such as edit 1");
    };
    // A profile can be called "1", so names win over positions.
    let target = rows
        .iter()
        .find(|row| row.name == *target)
        .or_else(|| {
            let index = target.parse::<usize>().ok()?.checked_sub(1)?;
            rows.get(index)
        })
        .with_context(|| format!("Unknown profile {target}"))?;
    let name = target.name.parse::<ProfileV2Name>()?;
    match *action {
        "show" => execute(store, prompt, Action::Show { name, json: false }),
        "edit" => {
            let before = store.read(&name)?;
            let changes = prompt.changes(&before)?;
            store.update(&name, &before, &changes.apply(&before)?)
        }
        "editor" => store.edit_in_editor(&name, prompt),
        "copy" => {
            let base = store.read(&name)?;
            let new_name = prompt.name(&format!("Name for the copy of {name}"))?;
            menu_create(store, prompt, &new_name, &base)
        }
        "rename" => {
            let new_name = prompt.name(&format!("New name for {name}"))?;
            store.rename(&name, &new_name)
        }
        "delete" | "remove" | "rm" => execute(
            store,
            prompt,
            Action::Delete {
                names: vec![name],
                yes: false,
            },
        ),
        _ => bail!("Unknown action {action}"),
    }
}

fn menu_create(
    store: &Store,
    prompt: &mut Prompt<'_>,
    name: &ProfileV2Name,
    base: &str,
) -> Result<()> {
    store.ensure_free(name)?;
    let changes = prompt.changes(base)?;
    store.create(name, &changes.apply(base)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn profiles_changes_keep_comments_and_nested_tables() -> Result<()> {
        let text = "# mine\nmodel = \"a\" # why\nmodel_context_window = 5\n\n[model_providers.x]\nname = \"X\"\n";
        let changes = Changes {
            set: vec![
                parse_setting("model=tencent/hy4")?,
                parse_setting("model_providers.x.stream_idle_timeout_ms=10")?,
                parse_setting("features.\"a.b\"=true")?,
            ],
            unset: vec!["model_context_window".to_string()],
        };
        assert_eq!(
            changes.apply(text)?,
            "# mine\nmodel = \"tencent/hy4\" # why\n\n[model_providers.x]\nname = \"X\"\nstream_idle_timeout_ms = 10\n\n[features]\n\"a.b\" = true\n"
        );
        for key in ["missing", "model.nested", "model_providers.y.name"] {
            let changes = Changes {
                set: Vec::new(),
                unset: vec![key.to_string()],
            };
            assert!(changes.apply(text).is_err(), "{key}");
        }
        assert!(set(&mut text.parse()?, "model.nested", 1.into()).is_err());
        assert!(set(&mut text.parse()?, "model_providers", 1.into()).is_err());
        Ok(())
    }

    #[test]
    fn profiles_redaction_covers_credentials_but_not_variable_names() -> Result<()> {
        let mut config: toml::Value = toml::from_str(
            r#"
            model = "m"
            [model_providers.x]
            env_key = "X_API_KEY"
            experimental_bearer_token = "secret"
            http_headers = { "x-api-key" = "secret", Other = "secret" }
            env_http_headers = { "x-api-key" = "X_VAR" }
            [mcp_servers.y]
            bearer_token_env_var = "Y_VAR"
            env = { ANY = "secret" }
            args = ["visible"]
            "#,
        )?;
        redact(&mut config, /*secret*/ false);
        let shown = toml::to_string(&config)?;
        assert!(!shown.contains("secret"), "{shown}");
        for visible in ["X_API_KEY", "X_VAR", "Y_VAR", "visible"] {
            assert!(shown.contains(visible), "{visible} missing from {shown}");
        }
        Ok(())
    }
}
