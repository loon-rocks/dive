//! Layered config loading and post-processing.

use crate::format::{self, LayerInfo};
use crate::model::Config;
use crate::pack::{check_pack_name, check_pack_path, LayerKind, PackEntry, PackLayer};
use crate::secrets::SecretSource;
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Where a config layer came from, for `dive config path`.
#[derive(Debug, Clone)]
pub struct LoadedConfig {
    pub config: Config,
    /// Files that contributed, in application order (earlier is overridden by later).
    pub sources: Vec<PathBuf>,
    pub layers: Vec<LayerInfo>,
    pub pack_layers: Vec<PackLayer>,
}

/// `~/.config/dive/config.toml` on every platform — CLI convention rather
/// than the OS-native config dir (`~/Library/Application Support` on macOS).
pub fn global_config_path() -> PathBuf {
    let config = dirs::home_dir()
        .map(|home| home.join(".config"))
        .unwrap_or_else(|| PathBuf::from("~/.config"));
    crate::legacy::resolve(&config.join("dive")).join("config.toml")
}

pub fn project_config_path() -> PathBuf {
    crate::legacy::project_dir(Path::new(".")).join("config.toml")
}

pub fn is_global_dir(dir: &Path) -> bool {
    let global = crate::expand_tilde(&global_config_path());
    let Some(global) = global.parent() else {
        return false;
    };
    match (dir.canonicalize(), global.canonicalize()) {
        (Ok(dir), Ok(global)) => dir == global,
        _ => dir == global,
    }
}

pub fn is_isolated(project_config: &Path) -> bool {
    std::fs::read_to_string(expand_tilde(project_config))
        .ok()
        .and_then(|raw| raw.parse::<toml::Table>().ok())
        .is_some_and(|table| isolates(&table))
}

fn isolates(table: &toml::Table) -> bool {
    table
        .get("project")
        .and_then(toml::Value::as_table)
        .and_then(|project| project.get("isolate"))
        .and_then(toml::Value::as_bool)
        .unwrap_or(false)
}

pub fn without_global_paths(config: &mut crate::Config) {
    let global = expand_tilde(&global_config_path());
    let Some(global) = global.parent() else {
        return;
    };
    let outside = |path: &PathBuf| !expand_tilde(path).starts_with(global);
    config.tools.paths.retain(outside);
    config.plans.paths.retain(outside);
}

pub fn without_project_paths(config: &mut crate::Config) {
    let absolute = |path: &PathBuf| crate::expand_tilde(path).is_absolute();
    config.tools.paths.retain(absolute);
    config.plans.paths.retain(absolute);
}

/// Load and merge the global and project config files.
///
/// Missing files are skipped; `~` in path values is expanded; `${VAR}`
/// references in string values are resolved from the environment.
///
/// A `${VAR}` whose variable is unset is a **deferred** error inside
/// `[providers.*]` and `[mcp.*]`: the value keeps its literal `${VAR}` text,
/// the entry's `missing_env` records the variable, and the error surfaces —
/// naming the variable — when that provider or server is actually used. This
/// keeps everything that never touches the entry (plan authoring, listing,
/// serving) working without the secret, and it is why `dive mcp serve` can
/// start and *explain* a missing key instead of dying before the handshake.
/// Anywhere else a missing variable still fails the load loudly — a path or
/// prompt carrying literal `${VAR}` text would be silently wrong everywhere.
pub fn load(secrets: &dyn SecretSource) -> Result<LoadedConfig> {
    load_from(&[global_config_path(), project_config_path()], secrets)
}

pub fn load_from(paths: &[PathBuf], secrets: &dyn SecretSource) -> Result<LoadedConfig> {
    load_layers(paths, secrets, true)
}

pub fn load_from_without_legacy(
    paths: &[PathBuf],
    secrets: &dyn SecretSource,
) -> Result<LoadedConfig> {
    load_layers(paths, secrets, false)
}

fn load_layers(
    paths: &[PathBuf],
    secrets: &dyn SecretSource,
    legacy: bool,
) -> Result<LoadedConfig> {
    let mut merged = toml::Table::new();
    let mut sources = Vec::new();
    let mut layers = Vec::new();
    let mut pack_layers = Vec::new();

    for path in paths {
        let path = expand_tilde(path);
        if !path.exists() {
            continue;
        }
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("reading config file {}", path.display()))?;
        let mut doc: toml_edit::DocumentMut = raw
            .parse()
            .with_context(|| format!("parsing config file {}", path.display()))?;
        let declared = format::declared_version(&doc)
            .map_err(anyhow::Error::msg)
            .with_context(|| format!("parsing config file {}", path.display()))?;
        let upgrade = format::upgrade(&mut doc, &path)
            .map_err(anyhow::Error::msg)
            .with_context(|| format!("migrating config file {}", path.display()))?;
        let mut table: toml::Table = doc
            .to_string()
            .parse()
            .with_context(|| format!("parsing config file {}", path.display()))?;
        table.remove(format::FORMAT_KEY);
        let packs = read_pack_entries(table.remove("packs"), &path)?;
        let kind = if path == expand_tilde(&global_config_path()) {
            LayerKind::Global
        } else {
            LayerKind::Project
        };
        if kind == LayerKind::Global && isolates(&table) {
            anyhow::bail!(
                "[project] isolate in {}: isolate belongs in a project's .dive/config.toml, where it stops that project reading the global config",
                path.display()
            );
        }
        pack_layers.push(PackLayer {
            kind,
            dir: path.parent().map(Path::to_path_buf).unwrap_or_default(),
            packs,
        });
        merge_tables(&mut merged, table);
        layers.push(LayerInfo {
            path: path.clone(),
            declared,
            version: upgrade.from,
            notes: upgrade.notes,
        });
        sources.push(path);
    }

    let project = project_id_of(&merged)?;
    let secrets = crate::secrets::InProject::new(secrets, project).isolated(isolates(&merged));
    let mut missing = Vec::new();
    let expanded = expand_env_in_value(toml::Value::Table(merged), "", &secrets, &mut missing)
        .context("expanding ${VAR} references in config")?;
    let mut config: Config = expanded
        .try_into()
        .context("config does not match the expected schema")?;
    distribute_missing_env(&mut config, missing)?;
    if legacy {
        settle_legacy_paths(&mut config);
    }
    for layer in &pack_layers {
        config.packs.extend(layer.packs.clone());
    }

    for (name, server) in &config.mcp {
        server.validate(name).map_err(anyhow::Error::msg)?;
    }
    config.check_model_types().map_err(anyhow::Error::msg)?;
    config.check_identities().map_err(anyhow::Error::msg)?;
    for (layer, source) in pack_layers.iter().zip(&sources) {
        if let Some(name) = layer
            .packs
            .keys()
            .find(|name| config.mcp.contains_key(*name))
        {
            anyhow::bail!(
                "[packs.{name}] in {}: '{name}' is also the name of the MCP server [mcp.{name}], and both would own {name}__ tool names; install the pack under another name",
                source.display()
            );
        }
    }

    Ok(LoadedConfig {
        config,
        sources,
        layers,
        pack_layers,
    })
}

fn settle_legacy_paths(config: &mut Config) {
    config.settings.data_dir = crate::legacy::resolve(&config.settings.data_dir);
    for path in config
        .plans
        .paths
        .iter_mut()
        .chain(config.tools.paths.iter_mut())
    {
        *path = crate::legacy::resolve(path);
    }
}

fn project_id_of(merged: &toml::Table) -> Result<Option<String>> {
    let Some(id) = merged
        .get("project")
        .and_then(toml::Value::as_table)
        .and_then(|project| project.get("id"))
    else {
        return Ok(None);
    };
    let Some(id) = id.as_str() else {
        anyhow::bail!("[project] id must be a string");
    };
    if !crate::secrets::is_project_id(id) {
        anyhow::bail!("[project] id {id:?} must be letters, digits and hyphens");
    }
    Ok(Some(id.to_string()))
}

pub fn project_id(paths: &[PathBuf]) -> Option<String> {
    let mut found = None;
    for path in paths {
        let Ok(raw) = std::fs::read_to_string(expand_tilde(path)) else {
            continue;
        };
        let Ok(table) = raw.parse::<toml::Table>() else {
            continue;
        };
        if let Ok(Some(id)) = project_id_of(&table) {
            found = Some(id);
        }
    }
    found
}

fn read_or_new(path: &Path) -> Result<String> {
    match std::fs::read_to_string(path) {
        Ok(raw) => Ok(raw),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(format!(
            "{} = {}\n",
            format::FORMAT_KEY,
            format::CONFIG_FORMAT
        )),
        Err(error) => Err(error).with_context(|| format!("reading config file {}", path.display())),
    }
}

fn write_config(path: &Path, doc: &toml_edit::DocumentMut) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let temp = path.with_extension("toml.tmp");
    std::fs::write(&temp, doc.to_string())
        .with_context(|| format!("writing {}", temp.display()))?;
    std::fs::rename(&temp, path).with_context(|| format!("writing {}", path.display()))
}

pub fn set_isolated(path: &Path, isolate: bool) -> Result<()> {
    if isolate && path.exists() {
        format::migrate_file(path).map_err(anyhow::Error::msg)?;
    }
    let raw = read_or_new(path)?;
    let mut doc: toml_edit::DocumentMut = raw
        .parse()
        .with_context(|| format!("parsing config file {}", path.display()))?;
    if isolate {
        doc.entry("project")
            .or_insert_with(toml_edit::table)
            .as_table_mut()
            .context("[project] must be a table")?
            .insert("isolate", toml_edit::value(true));
    } else if let Some(project) = doc.get_mut("project").and_then(|item| item.as_table_mut()) {
        project.remove("isolate");
        if project.is_empty() {
            doc.remove("project");
        }
    }
    write_config(path, &doc)
}

pub fn ensure_project_id(path: &Path) -> Result<String> {
    let raw = read_or_new(path)?;
    let table: toml::Table = raw
        .parse()
        .with_context(|| format!("parsing config file {}", path.display()))?;
    if let Some(id) = project_id_of(&table)? {
        return Ok(id);
    }
    let mut doc: toml_edit::DocumentMut = raw
        .parse()
        .with_context(|| format!("parsing config file {}", path.display()))?;
    let id = uuid::Uuid::new_v4().to_string();
    let project = doc
        .entry("project")
        .or_insert_with(toml_edit::table)
        .as_table_mut()
        .context("[project] must be a table")?;
    project.insert("id", toml_edit::value(id.clone()));
    write_config(path, &doc)?;
    Ok(id)
}

fn read_pack_entries(
    value: Option<toml::Value>,
    path: &Path,
) -> Result<BTreeMap<String, PackEntry>> {
    let table = match value {
        None => return Ok(BTreeMap::new()),
        Some(toml::Value::Table(table)) => table,
        Some(other) => anyhow::bail!(
            "[packs] in {} must be a table of pack entries, not a {}",
            path.display(),
            other.type_str()
        ),
    };
    let mut packs = BTreeMap::new();
    for (name, entry) in table {
        check_pack_name(&name)
            .map_err(|e| anyhow::anyhow!("[packs.{name}] in {}: {e}", path.display()))?;
        let entry: PackEntry = entry
            .try_into()
            .with_context(|| format!("reading [packs.{name}] in {}", path.display()))?;
        if entry.git.trim().is_empty() {
            anyhow::bail!(
                "[packs.{name}] in {}: git must not be empty",
                path.display()
            );
        }
        if let Err(e) = check_pack_path(&entry.path) {
            anyhow::bail!("[packs.{name}] in {}: path {e}", path.display());
        }
        packs.insert(name, entry);
    }
    Ok(packs)
}

/// Deep-merge `overlay` into `base`: tables merge recursively, everything
/// else (including arrays) is replaced wholesale.
fn merge_tables(base: &mut toml::Table, overlay: toml::Table) {
    for (key, value) in overlay {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(base_child)), toml::Value::Table(overlay_child)) => {
                merge_tables(base_child, overlay_child);
            }
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

/// Resolve `${VAR}` references in every string value. An unset variable
/// leaves the reference unexpanded and records it in `missing` under the
/// value's dotted path (`providers.anthropic.api_key`) — whether that is an
/// error, and when, is [`distribute_missing_env`]'s decision.
fn expand_env_in_value(
    value: toml::Value,
    path: &str,
    secrets: &dyn SecretSource,
    missing: &mut Vec<(String, String)>,
) -> Result<toml::Value> {
    let child = |path: &str, key: &str| {
        if path.is_empty() {
            key.to_string()
        } else {
            format!("{path}.{key}")
        }
    };
    Ok(match value {
        toml::Value::String(s) => toml::Value::String(expand_env(&s, path, secrets, missing)?),
        toml::Value::Array(items) => toml::Value::Array(
            items
                .into_iter()
                .enumerate()
                .map(|(index, item)| {
                    expand_env_in_value(item, &child(path, &index.to_string()), secrets, missing)
                })
                .collect::<Result<_>>()?,
        ),
        toml::Value::Table(table) => toml::Value::Table(
            table
                .into_iter()
                .map(|(k, v)| {
                    let expanded = expand_env_in_value(v, &child(path, &k), secrets, missing)?;
                    Ok((k, expanded))
                })
                .collect::<Result<_>>()?,
        ),
        other => other,
    })
}

fn expand_env(
    input: &str,
    path: &str,
    secrets: &dyn SecretSource,
    missing: &mut Vec<(String, String)>,
) -> Result<String> {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let end = after
            .find('}')
            .with_context(|| format!("unterminated ${{...}} in config value: {input:?}"))?;
        let var = &after[..end];
        match secrets.resolve(var) {
            Some(resolved) => out.push_str(&resolved.value),
            None => {
                missing.push((path.to_string(), var.to_string()));
                out.push_str(&rest[start..start + 2 + end + 1]);
            }
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Sort the unset `${VAR}` references onto whoever must report them.
///
/// `[providers.<name>]` and `[mcp.<name>]` entries own their references:
/// they stay loadable and carry the record in `missing_env`, erroring only
/// when used. A missing variable anywhere else fails the load, exactly as
/// every missing variable used to — secrets must never silently become
/// empty strings or literal `${VAR}` text.
fn distribute_missing_env(config: &mut Config, missing: Vec<(String, String)>) -> Result<()> {
    for (path, var) in missing {
        let mut parts = path.splitn(3, '.');
        let entry = match (parts.next(), parts.next(), parts.next()) {
            (Some("providers"), Some(name), Some(field)) => config
                .providers
                .get_mut(name)
                .map(|provider| (&mut provider.missing_env, field)),
            (Some("mcp"), Some(name), Some(field)) => config
                .mcp
                .get_mut(name)
                .map(|server| (&mut server.missing_env, field)),
            (Some("storage"), Some("url"), None) => {
                config.storage.missing_env.push(crate::model::MissingEnv {
                    field: "url".to_string(),
                    var,
                });
                continue;
            }
            (Some("storage"), Some("files"), Some(field)) => {
                if let Some(files) = config.storage.files.as_mut() {
                    files.missing_env.push(crate::model::MissingEnv {
                        field: field.to_string(),
                        var,
                    });
                    continue;
                }
                None
            }
            (Some("telemetry"), Some(head), rest) => {
                let field = match rest {
                    Some(rest) => format!("{head}.{rest}"),
                    None => head.to_string(),
                };
                config
                    .telemetry
                    .missing_env
                    .push(crate::model::MissingEnv { field, var });
                continue;
            }
            _ => None,
        };
        match entry {
            Some((missing_env, field)) => missing_env.push(crate::model::MissingEnv {
                field: field.to_string(),
                var,
            }),
            None => {
                anyhow::bail!("environment variable {var} referenced in config ({path}) is not set; set it, or store it with `dive secret set {var}`")
            }
        }
    }
    Ok(())
}

/// Expand a leading `~/` to the user's home directory.
pub fn expand_tilde(path: &Path) -> PathBuf {
    if let Ok(stripped) = path.strip_prefix("~") {
        if let Some(home) = dirs::home_dir() {
            return home.join(stripped);
        }
    }
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_global_workspace_drops_project_relative_tool_and_plan_paths() {
        let mut config = crate::Config::default();
        config.tools.paths = vec![
            PathBuf::from("./.dive/tools"),
            PathBuf::from("~/.config/dive/tools"),
        ];
        config.plans.paths = vec![PathBuf::from("./.dive/plans"), PathBuf::from("/srv/plans")];
        without_project_paths(&mut config);
        assert_eq!(config.tools.paths, [PathBuf::from("~/.config/dive/tools")]);
        assert_eq!(config.plans.paths, [PathBuf::from("/srv/plans")]);
    }
    use crate::model::{ModelChoice, ModelKind, ModelRoles, ProviderKind, Role};
    use crate::secrets::{EnvSource, Origin, Resolved};

    fn write(dir: &Path, name: &str, contents: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, contents).unwrap();
        path
    }

    fn load_from(paths: &[PathBuf]) -> Result<LoadedConfig> {
        super::load_from(paths, &EnvSource)
    }

    #[derive(Debug)]
    struct Stored(Vec<(&'static str, &'static str)>);

    impl SecretSource for Stored {
        fn resolve(&self, name: &str) -> Option<Resolved> {
            EnvSource.resolve(name).or_else(|| {
                self.0
                    .iter()
                    .find(|(stored, _)| *stored == name)
                    .map(|(_, value)| Resolved {
                        value: value.to_string(),
                        source: Origin::Store,
                    })
            })
        }
    }

    #[test]
    fn a_provider_key_and_an_mcp_header_come_from_the_secret_source_when_the_environment_misses() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "config.toml",
            r#"
            [providers.anthropic]
            type = "anthropic"
            api_key = "${DIVE_TEST_STORED_KEY_ONLY}"

            [mcp.linear]
            url = "https://mcp.linear.app/mcp"
            headers = { Authorization = "Bearer ${DIVE_TEST_STORED_TOKEN_ONLY}" }
            "#,
        );
        let stored = Stored(vec![
            ("DIVE_TEST_STORED_KEY_ONLY", "sk-from-store"),
            ("DIVE_TEST_STORED_TOKEN_ONLY", "lin-from-store"),
        ]);
        let loaded = super::load_from(&[path], &stored).unwrap();
        let provider = &loaded.config.providers["anthropic"];
        assert_eq!(provider.api_key.as_deref(), Some("sk-from-store"));
        assert!(provider.missing_env.is_empty());
        let server = &loaded.config.mcp["linear"];
        assert_eq!(
            server.headers.get("Authorization").map(String::as_str),
            Some("Bearer lin-from-store")
        );
        assert!(server.missing_env.is_empty());
    }

    #[test]
    fn a_name_missing_from_every_source_keeps_the_deferred_missing_env_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "config.toml",
            r#"
            [providers.openai]
            type = "openai"
            api_key = "${DIVE_TEST_IN_NO_SOURCE}"
            "#,
        );
        let stored = Stored(vec![("DIVE_TEST_SOMETHING_ELSE", "x")]);
        let loaded = super::load_from(&[path], &stored).unwrap();
        assert_eq!(
            loaded.config.providers["openai"].missing_env,
            vec![crate::model::MissingEnv {
                field: "api_key".into(),
                var: "DIVE_TEST_IN_NO_SOURCE".into(),
            }]
        );
    }

    #[test]
    fn pricing_parses_and_defaults_the_cache_rates() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "config.toml",
            r#"
[pricing."claude-sonnet-5"]
input = 3.0
output = 15.0

[pricing."claude-haiku-4-5"]
input = 1.0
output = 5.0
cache_write = 9.99
cache_read = 0.01
"#,
        );
        let pricing = load_from(&[path]).unwrap().config.pricing;

        // Unset cache rates derive from `input`, so the common case is two
        // lines of config rather than four.
        let sonnet = &pricing["claude-sonnet-5"];
        assert_eq!(sonnet.cache_write_rate(), 3.75);
        assert_eq!(sonnet.cache_read_rate(), 0.30);

        // An explicit rate wins over the derived one — providers price cache
        // differently and the defaults must not be load-bearing.
        let haiku = &pricing["claude-haiku-4-5"];
        assert_eq!(haiku.cache_write_rate(), 9.99);
        assert_eq!(haiku.cache_read_rate(), 0.01);
    }

    #[test]
    fn pricing_is_absent_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "config.toml", "[settings]\n");
        assert!(load_from(&[path]).unwrap().config.pricing.is_empty());
    }

    #[test]
    fn standard_and_custom_roles_share_one_shape_and_one_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "config.toml",
            r#"
version = 2

[models.default]
provider = "p"
model = "m"

[models.judge]
provider = "p"
model = "judge-model"

[models.nano]
provider = "p"
model = "nano-model"
description = "fast and cheap"
"#,
        );
        let loaded = load_from(&[path]).unwrap();
        let models = &loaded.config.models;
        assert_eq!(models.get("nano").unwrap().model, "nano-model");
        assert_eq!(
            models.get("nano").unwrap().description.as_deref(),
            Some("fast and cheap")
        );
        assert_eq!(models.resolve("nano").unwrap().model, "nano-model");
        assert_eq!(
            models.resolve_role(Role::Judge).unwrap().model,
            "judge-model"
        );
        assert_eq!(models.resolve_role(Role::Solver).unwrap().model, "m");
        assert_eq!(models.resolve("solver").unwrap().model, "m");
        assert_eq!(models.resolve("default").unwrap().model, "m");
        assert!(models.resolve("bogus").is_none());
        assert_eq!(
            models.known_names(),
            vec![
                "architect",
                "chat",
                "default",
                "drafter",
                "judge",
                "nano",
                "outliner",
                "planner",
                "repair",
                "solver"
            ]
        );
        let no_default = ModelRoles::from([("nano", models.get("nano").unwrap().clone())]);
        assert_eq!(no_default.known_names(), vec!["nano"]);
        assert_eq!(
            models.described().map(|(name, _)| name).collect::<Vec<_>>(),
            vec!["chat", "default", "judge", "nano", "solver"],
            "a standard role that falls back to default is offered under its own name"
        );
        assert_eq!(models.description_of("nano"), Some("fast and cheap"));
        assert_eq!(
            models.description_of("judge"),
            Some(Role::Judge.description())
        );
        assert_eq!(
            models.description_of("planner"),
            Some(Role::Planner.description())
        );
        assert_eq!(models.description_of("decider"), None);
        assert_eq!(no_default.described().count(), 1);
        assert_eq!(
            models.names().collect::<Vec<_>>(),
            vec!["default", "judge", "nano"]
        );
        assert!(ModelRoles::default().resolve("chat").is_none());
    }

    #[test]
    fn every_chat_role_falls_back_to_default_and_nothing_else() {
        let choice = |model: &str| ModelChoice {
            kind: None,
            provider: "p".into(),
            model: model.into(),
            temperature: None,
            description: None,
            fallbacks: Vec::new(),
            context_window: None,
            images: None,
        };
        let with_planner = ModelRoles::from([
            ("default", choice("default-model")),
            ("planner", choice("planner-model")),
        ]);
        assert_eq!(
            with_planner.resolve_role(Role::Outliner).unwrap().model,
            "default-model"
        );
        let with_chat = ModelRoles::from([
            ("default", choice("default-model")),
            ("chat", choice("chat-model")),
        ]);
        for role in [Role::Architect, Role::Drafter] {
            assert_eq!(with_chat.resolve_role(role).unwrap().model, "default-model");
        }
        let default_only = ModelRoles::from([("default", choice("default-model"))]);
        assert_eq!(
            default_only.resolve_role(Role::Outliner).unwrap().model,
            "default-model"
        );
        let own_entry = ModelRoles::from([
            ("planner", choice("planner-model")),
            ("outliner", choice("outliner-model")),
        ]);
        assert_eq!(
            own_entry.resolve("outliner").unwrap().model,
            "outliner-model"
        );
    }

    fn load_error(body: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "config.toml", body);
        format!("{:#}", load_from(&[path]).unwrap_err())
    }

    #[test]
    fn a_role_takes_its_type_from_its_type_key_never_its_provider() {
        let err = load_error(
            r#"
[providers.g]
type = "gemini"

[models.art]
provider = "g"
model = "gemini-3-pro-image"
"#,
        );
        assert!(
            err.contains(r#"models.art is a chat role, but provider "g" serves image models; set type = "image""#),
            "{err}"
        );
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "config.toml",
            r#"
[providers.g]
type = "gemini"

[models.art]
type = "image"
provider = "g"
model = "gemini-3-pro-image"

[models.image]
provider = "g"
model = "gemini-nano-banana-2.1"
"#,
        );
        let loaded = load_from(&[path]).unwrap();
        let models = &loaded.config.models;
        assert_eq!(models.kind_of("art"), Some(ModelKind::Image));
        assert_eq!(models.kind_of("image"), Some(ModelKind::Image));
        assert!(models.resolve_role(Role::Image).is_some());
    }

    #[test]
    fn a_standard_role_keeps_its_fixed_type() {
        let err = load_error(
            r#"
[providers.p]
type = "anthropic"

[models.judge]
type = "image"
provider = "p"
model = "m"
"#,
        );
        assert!(
            err.contains(r#"models.judge is a standard chat role, so it can't be type = "image""#),
            "{err}"
        );
    }

    #[test]
    fn the_image_role_never_falls_back_to_default_and_fallbacks_share_its_type() {
        let err = load_error(
            r#"
[providers.p]
type = "anthropic"

[providers.g]
type = "gemini"

[models.default]
provider = "p"
model = "m"

[models.image]
provider = "g"
model = "i"
fallbacks = [{ provider = "p", model = "m" }]
"#,
        );
        assert!(
            err.contains(r#"models.image is an image role, but provider "p" serves chat models"#),
            "{err}"
        );
    }

    #[test]
    fn the_decider_role_never_falls_back_to_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "config.toml",
            r#"
[providers.p]
type = "anthropic"

[providers.ts]
type = "systemone"

[models.default]
provider = "p"
model = "m"
"#,
        );
        let loaded = load_from(&[path]).unwrap();
        let models = &loaded.config.models;
        assert!(models.resolve_role(Role::Decider).is_none());
        assert!(!models.known_names().contains(&"decider"));
        assert_eq!(models.resolve_role(Role::Judge).unwrap().model, "m");
        assert_eq!(
            loaded.config.providers["ts"].kind.kinds(),
            [ModelKind::Decision]
        );
        assert_eq!(Role::Decider.kind(), ModelKind::Decision);
    }

    #[test]
    fn context_window_is_read_on_roles_and_fallbacks() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "config.toml",
            r#"
[providers.ts]
type = "systemone"

[providers.local]
type = "systemone"
base_url = "http://127.0.0.1:8080"

[models.decider]
provider = "ts"
model = "jev-latest"
context_window = 32000
fallbacks = [{ provider = "local", model = "openjev-latest", context_window = 16000 }]
"#,
        );
        let loaded = load_from(&[path]).unwrap();
        let decider = loaded.config.models.resolve_role(Role::Decider).unwrap();
        assert_eq!(decider.context_window, Some(32000));
        assert_eq!(decider.fallbacks[0].context_window, Some(16000));
    }

    #[test]
    fn a_version_1_layer_hoists_named_models_into_roles() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "config.toml",
            r#"
[models]
default = { provider = "p", model = "m" }
embedder = { provider = "p", model = "e", dimensions = 768 }

[models.named.nano]
provider = "p"
model = "nano-model"
"#,
        );
        let loaded = load_from(&[path]).unwrap();
        let models = &loaded.config.models;
        assert_eq!(models.get("nano").unwrap().model, "nano-model");
        assert_eq!(models.get("embedder").unwrap().model, "e");
        assert!(models.get("named").is_none());
        assert_eq!(loaded.layers[0].version, 1);
        assert_eq!(
            loaded.layers[0].notes,
            vec![
                "dropped models.embedder.dimensions: Dive no longer reads it",
                "models.embedder is no longer a standard role: it stays as a custom role that nothing consults"
            ]
        );
    }

    #[test]
    fn a_version_1_named_model_that_collides_with_a_role_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "config.toml",
            r#"
[models]
judge = { provider = "p", model = "m" }

[models.named.judge]
provider = "p"
model = "other"
"#,
        );
        let err = format!("{:#}", load_from(&[path]).unwrap_err());
        assert!(err.contains("models.named.judge"), "{err}");
        assert!(err.contains("models.judge"), "{err}");
    }

    #[test]
    fn model_fallbacks_parse_and_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "config.toml",
            r#"
[models.chat]
provider = "anthropic"
model = "claude-sonnet-5"
fallbacks = [
    { provider = "openai", model = "gpt-5" },
    { provider = "local", model = "llama", temperature = 0.1 },
]
"#,
        );
        let loaded = load_from(&[path]).unwrap();
        let chat = loaded.config.models.get("chat").unwrap();
        assert_eq!(chat.fallbacks.len(), 2);
        assert_eq!(chat.fallbacks[0].provider, "openai");
        assert_eq!(chat.fallbacks[0].temperature, None);
        assert_eq!(chat.fallbacks[1].model, "llama");
        assert_eq!(chat.fallbacks[1].temperature, Some(0.1));

        // Serialize → parse round-trips, and entries without fallbacks
        // stay backward-compatible (field omitted, defaults to empty).
        let rendered = toml::to_string(&loaded.config).unwrap();
        let reparsed: Config = toml::from_str(&rendered).unwrap();
        assert_eq!(reparsed.models.get("chat").unwrap().fallbacks.len(), 2);
        assert!(loaded
            .config
            .models
            .all_choices()
            .all(|c| c.provider == "anthropic"));
    }

    #[test]
    fn merges_layers_with_project_overriding_global() {
        let dir = tempfile::tempdir().unwrap();
        let global = write(
            dir.path(),
            "global.toml",
            r#"
            [settings]
            history_limit = 10

            [models.default]
            provider = "anthropic"
            model = "claude-sonnet-5"

            [providers.anthropic]
            type = "anthropic"
            "#,
        );
        let project = write(
            dir.path(),
            "project.toml",
            r#"
            [settings]
            history_limit = 50

            [models.planner]
            provider = "anthropic"
            model = "claude-fable-5"
            "#,
        );

        let loaded = load_from(&[global, project]).unwrap();
        assert_eq!(loaded.config.settings.history_limit, 50);
        // Non-overridden defaults from the global layer survive the merge.
        assert_eq!(
            loaded.config.models.get("default").unwrap().model,
            "claude-sonnet-5"
        );
        assert_eq!(
            loaded.config.models.get("planner").unwrap().model,
            "claude-fable-5"
        );
        assert_eq!(loaded.sources.len(), 2);
    }

    #[test]
    fn expands_env_vars_when_set() {
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("DIVE_TEST_KEY", "sk-123");
        let path = write(
            dir.path(),
            "config.toml",
            r#"
            [providers.anthropic]
            type = "anthropic"
            api_key = "${DIVE_TEST_KEY}"
            "#,
        );
        let loaded = load_from(std::slice::from_ref(&path)).unwrap();
        let provider = &loaded.config.providers["anthropic"];
        assert_eq!(provider.kind, ProviderKind::Anthropic);
        assert_eq!(provider.api_key.as_deref(), Some("sk-123"));
        assert!(provider.missing_env.is_empty());
    }

    #[test]
    fn a_missing_var_in_a_provider_defers_instead_of_failing_the_load() {
        // The whole config must stay loadable: plan authoring, listing, and
        // `dive mcp serve` all work without the secret. The provider itself
        // carries the record and errors when a model resolves to it.
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "config.toml",
            r#"
            [providers.openai]
            type = "openai"
            api_key = "${DIVE_TEST_KEY_DOES_NOT_EXIST}"
            "#,
        );
        let loaded = load_from(&[path]).unwrap();
        let provider = &loaded.config.providers["openai"];
        // The value keeps the literal reference — visible in `config show`,
        // and obviously wrong if it ever leaks past the missing_env check.
        assert_eq!(
            provider.api_key.as_deref(),
            Some("${DIVE_TEST_KEY_DOES_NOT_EXIST}")
        );
        assert_eq!(
            provider.missing_env,
            vec![crate::model::MissingEnv {
                field: "api_key".into(),
                var: "DIVE_TEST_KEY_DOES_NOT_EXIST".into(),
            }]
        );
    }

    #[test]
    fn a_missing_var_in_an_mcp_server_defers_with_its_field_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "config.toml",
            r#"
            [mcp.linear]
            url = "https://mcp.linear.app/mcp"
            headers = { Authorization = "Bearer ${DIVE_TEST_TOKEN_DOES_NOT_EXIST}" }
            "#,
        );
        let loaded = load_from(&[path]).unwrap();
        let server = &loaded.config.mcp["linear"];
        assert_eq!(
            server.missing_env,
            vec![crate::model::MissingEnv {
                field: "headers.Authorization".into(),
                var: "DIVE_TEST_TOKEN_DOES_NOT_EXIST".into(),
            }]
        );
        // The describe helper is what the manager's refusal quotes.
        assert_eq!(
            crate::model::describe_missing_env("mcp.linear", &server.missing_env),
            "environment variable DIVE_TEST_TOKEN_DOES_NOT_EXIST \
             (mcp.linear.headers.Authorization) is not set; set it, or store it with \
             `dive secret set DIVE_TEST_TOKEN_DOES_NOT_EXIST`"
        );
    }

    #[test]
    fn a_missing_var_outside_providers_and_mcp_still_fails_the_load() {
        // A data_dir (or prompt, or plan path) carrying literal `${VAR}` text
        // would be silently wrong everywhere, so only the two entry kinds
        // that can report the problem at use time get the deferral.
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "config.toml",
            r#"
            [settings]
            data_dir = "${DIVE_TEST_DIR_DOES_NOT_EXIST}"
            "#,
        );
        let err = load_from(&[path]).unwrap_err();
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains("DIVE_TEST_DIR_DOES_NOT_EXIST")
                && rendered.contains("settings.data_dir"),
            "{rendered}"
        );
    }

    #[test]
    fn mcp_server_requires_exactly_one_transport() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "config.toml",
            r#"
            [mcp.broken]
            args = ["run"]
            "#,
        );
        let err = load_from(&[path]).unwrap_err();
        assert!(err.to_string().contains("broken"));
    }

    #[test]
    fn missing_files_yield_default_config() {
        let loaded = load_from(&[PathBuf::from("/nonexistent/config.toml")]).unwrap();
        assert!(loaded.sources.is_empty());
        assert_eq!(loaded.config.settings.max_agent_iterations, 15);
        assert_eq!(loaded.config.settings.planning_attempts, 2);
    }

    #[test]
    fn prompt_overrides_parse_and_layer() {
        let dir = tempfile::tempdir().unwrap();
        let global = write(
            dir.path(),
            "global.toml",
            r#"
            [prompts]
            chat = "global chat prompt"
            workbench = "global workbench addendum"
            "#,
        );
        let project = write(
            dir.path(),
            "project.toml",
            r#"
            [prompts]
            chat = "project chat prompt"
            "#,
        );
        let loaded = load_from(&[global, project]).unwrap();
        assert_eq!(
            loaded.config.prompts.chat.as_deref(),
            Some("project chat prompt")
        );
        // The workbench override from the global layer survives the merge.
        assert_eq!(
            loaded.config.prompts.workbench.as_deref(),
            Some("global workbench addendum")
        );
        // And both default to unset.
        let empty = load_from(&[]).unwrap();
        assert!(empty.config.prompts.chat.is_none());
        assert!(empty.config.prompts.workbench.is_none());
    }

    #[test]
    fn version_3_tool_packs_become_pack_entries_and_default_paths_survive() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "config.toml",
            r#"
            version = 3
            [tools]
            packs = ["github"]
            "#,
        );
        let loaded = load_from(&[path]).unwrap();
        assert_eq!(
            loaded.config.packs["github"].git,
            "github.com/loon-rocks/packs"
        );
        assert_eq!(loaded.config.packs["github"].path, "github");
        assert_eq!(loaded.config.tools.paths.len(), 2);
    }

    #[test]
    fn telemetry_is_off_by_default_and_parses_when_set() {
        use crate::model::TelemetryProtocol;
        let empty = load_from(&[]).unwrap().config.telemetry;
        assert!(empty.endpoint.is_none());
        assert!(empty.signal_url("v1/traces").is_none());
        assert_eq!(empty.protocol, TelemetryProtocol::HttpProtobuf);
        assert_eq!(empty.service_name(), "dive");
        assert_eq!(empty.timeout_secs(), 30);
        assert!(!empty.capture_content);
        assert!(!empty.logs);

        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "config.toml",
            r#"
            [telemetry]
            endpoint = "http://localhost:4318/"
            protocol = "http/json"
            timeout_secs = 3
            service_name = "dive-dev"
            capture_content = false
            logs = true
            headers = { "x-langfuse-ingestion-version" = "4" }
            resource = { "deployment.environment" = "dev" }
            "#,
        );
        let telemetry = load_from(&[path]).unwrap().config.telemetry;
        assert_eq!(
            telemetry.signal_url("v1/traces").as_deref(),
            Some("http://localhost:4318/v1/traces")
        );
        assert_eq!(telemetry.protocol, TelemetryProtocol::HttpJson);
        assert_eq!(telemetry.timeout_secs(), 3);
        assert_eq!(telemetry.service_name(), "dive-dev");
        assert!(!telemetry.capture_content && telemetry.logs);
        assert_eq!(telemetry.headers["x-langfuse-ingestion-version"], "4");
        assert_eq!(telemetry.resource["deployment.environment"], "dev");
        assert!(telemetry.missing_env.is_empty());
    }

    #[test]
    fn a_trace_keeps_content_whole_unless_told_otherwise() {
        let empty = load_from(&[]).unwrap().config.trace;
        assert!(empty.content);
        assert_eq!(empty.clip_bytes, None);
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "config.toml",
            "version = 5\n[trace]\ncontent = false\nclip_bytes = 2048\n",
        );
        let trace = load_from(&[path]).unwrap().config.trace;
        assert!(!trace.content);
        assert_eq!(trace.clip_bytes, Some(2048));
    }

    #[test]
    fn standard_otel_variables_override_the_telemetry_section() {
        use crate::model::{TelemetryConfig, TelemetryProtocol};
        let mut configured = TelemetryConfig {
            endpoint: Some("http://from-config".into()),
            service_name: Some("from-config".into()),
            ..Default::default()
        };
        configured
            .headers
            .insert("Authorization".into(), "Basic from-config".into());
        configured.headers.insert("x-keep".into(), "1".into());

        let env = |name: &str| -> Option<String> {
            match name {
                "OTEL_EXPORTER_OTLP_ENDPOINT" => {
                    Some("https://cloud.langfuse.com/api/public/otel".into())
                }
                "OTEL_EXPORTER_OTLP_PROTOCOL" => Some("http/json".into()),
                "OTEL_EXPORTER_OTLP_TIMEOUT" => Some("2500".into()),
                "OTEL_SERVICE_NAME" => Some("from-env".into()),
                "OTEL_EXPORTER_OTLP_HEADERS" => {
                    Some("Authorization=Basic cGs6c2s=, x-langfuse-ingestion-version=4".into())
                }
                _ => None,
            }
        };
        let resolved = configured.with_env(&env).unwrap();
        assert_eq!(
            resolved.signal_url("v1/logs").as_deref(),
            Some("https://cloud.langfuse.com/api/public/otel/v1/logs")
        );
        assert_eq!(resolved.protocol, TelemetryProtocol::HttpJson);
        assert_eq!(resolved.timeout_secs(), 3);
        assert_eq!(resolved.service_name(), "from-env");
        assert_eq!(resolved.headers["Authorization"], "Basic cGs6c2s=");
        assert_eq!(resolved.headers["x-langfuse-ingestion-version"], "4");
        assert_eq!(resolved.headers["x-keep"], "1");

        let untouched = configured.with_env(&|_| None).unwrap();
        assert_eq!(untouched.endpoint.as_deref(), Some("http://from-config"));
        assert_eq!(untouched.headers.len(), 2);

        let bad_protocol = |name: &str| -> Option<String> {
            (name == "OTEL_EXPORTER_OTLP_PROTOCOL").then(|| "grpc".to_string())
        };
        let err = configured.with_env(&bad_protocol).unwrap_err();
        assert!(err.contains("grpc"), "{err}");
    }

    #[test]
    fn a_missing_var_in_telemetry_defers_with_its_field_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "config.toml",
            r#"
            [telemetry]
            endpoint = "http://localhost:4318"
            headers = { Authorization = "Basic ${DIVE_TEST_LANGFUSE_DOES_NOT_EXIST}" }
            "#,
        );
        let loaded = load_from(&[path]).unwrap();
        let telemetry = &loaded.config.telemetry;
        assert_eq!(
            telemetry.missing_env,
            vec![crate::model::MissingEnv {
                field: "headers.Authorization".into(),
                var: "DIVE_TEST_LANGFUSE_DOES_NOT_EXIST".into(),
            }]
        );
        assert_eq!(
            crate::model::describe_missing_env("telemetry", &telemetry.missing_env),
            "environment variable DIVE_TEST_LANGFUSE_DOES_NOT_EXIST \
             (telemetry.headers.Authorization) is not set; set it, or store it with \
             `dive secret set DIVE_TEST_LANGFUSE_DOES_NOT_EXIST`"
        );
    }

    #[test]
    fn each_layer_keeps_its_own_packs_and_the_project_entry_replaces_the_global_one_whole() {
        let global_dir = tempfile::tempdir().unwrap();
        let project_dir = tempfile::tempdir().unwrap();
        let global = write(
            global_dir.path(),
            "config.toml",
            r#"
[packs.example]
git = "github.com/acme/dive-pack-example"
ref = "v1"
include = ["plan__*"]

[packs.shared]
git = "github.com/acme/pack-shared"
"#,
        );
        let project = write(
            project_dir.path(),
            "config.toml",
            r#"
[packs.example]
git = "github.com/fork/dive-pack-example"
"#,
        );
        let loaded = load_from(&[global, project]).unwrap();
        assert_eq!(loaded.pack_layers.len(), 2);
        assert_eq!(loaded.pack_layers[0].dir, global_dir.path());
        assert_eq!(
            loaded.pack_layers[0].packs.keys().collect::<Vec<_>>(),
            ["example", "shared"]
        );
        assert_eq!(loaded.pack_layers[0].packs["example"].include, ["plan__*"]);
        assert_eq!(loaded.pack_layers[1].dir, project_dir.path());
        assert_eq!(
            loaded.pack_layers[1].packs.keys().collect::<Vec<_>>(),
            ["example"]
        );
        let example = &loaded.config.packs["example"];
        assert_eq!(example.git, "github.com/fork/dive-pack-example");
        assert_eq!(example.reference, None);
        assert!(example.include.is_empty());
        assert_eq!(
            loaded.config.packs["shared"].git,
            "github.com/acme/pack-shared"
        );
    }

    #[test]
    fn an_unknown_key_in_a_pack_entry_is_refused_naming_the_table_and_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "config.toml",
            "[packs.example]\ngit = \"github.com/acme/x\"\nbranch = \"main\"\n",
        );
        let err = format!("{:#}", load_from(&[path]).unwrap_err());
        assert!(err.contains("[packs.example]"), "{err}");
        assert!(err.contains("branch"), "{err}");
    }

    #[test]
    fn a_pack_entry_needs_a_git_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "config.toml", "[packs.example]\nref = \"v1\"\n");
        let err = format!("{:#}", load_from(&[path]).unwrap_err());
        assert!(err.contains("[packs.example]"), "{err}");
        assert!(err.contains("git"), "{err}");
        let path = write(dir.path(), "config.toml", "[packs.example]\ngit = \"\"\n");
        let err = format!("{:#}", load_from(&[path]).unwrap_err());
        assert!(
            err.contains("[packs.example]") && err.contains("git must not be empty"),
            "{err}"
        );
        let path = write(dir.path(), "config.toml", "packs = 3\n");
        let err = format!("{:#}", load_from(&[path]).unwrap_err());
        assert!(err.contains("[packs]"), "{err}");
    }

    #[test]
    fn pack_names_follow_the_naming_rules() {
        let dir = tempfile::tempdir().unwrap();
        for (name, expected) in [
            ("Example", "lowercase"),
            ("my__pack", "'__'"),
            ("a_name_that_is_far_too_long", "limit is 20"),
            ("builtin", "reserved"),
        ] {
            let path = write(
                dir.path(),
                "config.toml",
                &format!("[packs.{name}]\ngit = \"github.com/acme/x\"\n"),
            );
            let err = format!("{:#}", load_from(&[path]).unwrap_err());
            assert!(err.contains(&format!("[packs.{name}]")), "{err}");
            assert!(err.contains(expected), "{name}: {err}");
        }
    }

    #[test]
    fn a_pack_may_not_share_its_name_with_an_mcp_server_in_any_layer() {
        let dir = tempfile::tempdir().unwrap();
        let global = write(
            dir.path(),
            "global.toml",
            "[mcp.linear]\nurl = \"https://mcp.linear.app/mcp\"\n",
        );
        let project = write(
            dir.path(),
            "project.toml",
            "[packs.linear]\ngit = \"github.com/acme/pack-linear\"\n",
        );
        let err = format!("{:#}", load_from(&[global, project.clone()]).unwrap_err());
        assert!(err.contains("[packs.linear]"), "{err}");
        assert!(err.contains("[mcp.linear]"), "{err}");
        assert!(err.contains(&project.display().to_string()), "{err}");
    }

    #[test]
    fn a_pack_path_must_be_a_normalized_directory_inside_the_repository() {
        let dir = tempfile::tempdir().unwrap();
        for bad in ["../x", "/x", "x/", "x//y", "./x", "x/../y"] {
            let path = write(
                dir.path(),
                "config.toml",
                &format!("[packs.x]\ngit = \"github.com/acme/packs\"\npath = \"{bad}\"\n"),
            );
            let err = format!("{:#}", load_from(&[path]).unwrap_err());
            assert!(err.contains("[packs.x]"), "{err}");
            assert!(err.contains(&format!("path '{bad}'")), "{err}");
        }
        let path = write(
            dir.path(),
            "config.toml",
            "[packs.x]\ngit = \"github.com/acme/packs\"\npath = \"tools/x\"\n",
        );
        assert_eq!(
            load_from(&[path]).unwrap().config.packs["x"].path,
            "tools/x"
        );
    }

    #[test]
    fn an_mcp_server_may_not_take_a_reserved_name() {
        let dir = tempfile::tempdir().unwrap();
        for name in crate::pack::RESERVED_NAMES {
            let path = write(
                dir.path(),
                "config.toml",
                &format!("[mcp.{name}]\nurl = \"http://localhost\"\n"),
            );
            let err = format!("{:#}", load_from(&[path]).unwrap_err());
            assert!(err.contains(&format!("[mcp.{name}]")), "{err}");
            assert!(err.contains("reserved"), "{err}");
        }
    }
}
