//! Engine startup that mirrors an interactive `nu` session: the same commands, environment,
//! library and plugin directories, plugin registry and startup files, and the hooks and
//! environment updates `nu`'s REPL runs around each command line.

use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use nu_cli::{
    StartupFileKind, eval_config_contents_with_kind, eval_default_prompts, eval_source,
    gather_parent_env_vars, read_plugin_file,
};
use nu_cmd_base::hook::{eval_env_change_hook, eval_pre_execution_hooks, eval_pre_prompt_hooks};
use nu_config::{CliOverrides, ConfigFileKind, NushellConfigDirs, SystemEnv, resolve_paths};
use nu_engine::convert_env_values;
use nu_protocol::engine::{EngineState, Stack, StateWorkingSet};
use nu_protocol::{
    Config, IntoValue, PipelineData, PluginRegistryFile, Signals, Span, Type, Value, record,
    report_shell_error,
};
use nu_std::load_standard_library;

/// The version of the nu crates sisko is built with.
pub(crate) fn nu_version() -> String {
    // A new registry file records the version of the nu-protocol crate writing it, and the nu
    // crates of one build share a version.
    PluginRegistryFile::default().nushell_version
}

/// Build an engine the way `nu` starts an interactive session.
///
/// Registers the commands the `nu` binary registers, resolves the config directories, imports the
/// parent environment, sets `NU_LIB_DIRS` and `NU_PLUGIN_DIRS`, and loads the standard library.
/// With `with_startup_files`, it then runs [`load_startup_files`], as `nu` does unless started
/// with `--no-config-file`.
///
/// # Arguments
///
/// * `interrupt` - Flag that interrupts the running evaluation when set
/// * `with_startup_files` - Whether to load the plugin registry and the startup files
///
/// # Returns
///
/// The engine and the stack the startup files ran on. Later evaluations must use that stack, so
/// the variables the startup files define stay in scope.
///
/// # Errors
///
/// Returns an error if the current directory can't be read, the shared in-memory SQLite database
/// can't be opened, or the standard library fails to load.
pub(crate) fn boot(
    interrupt: Arc<AtomicBool>,
    with_startup_files: bool,
) -> Result<(EngineState, Stack)> {
    // Applies NU_EXPERIMENTAL_OPTIONS before any command is registered. The returned warnings
    // only name entries that were ignored.
    let _ = nu_experimental::parse_env();

    let mut engine_state = add_command_context(EngineState::new());
    engine_state.set_signals(Signals::new(interrupt));
    nu_command::tls::CRYPTO_PROVIDER.default();
    nu_command::init_shared_memory_db().context("open the shared in-memory SQLite database")?;

    let cwd = std::env::current_dir().context("current directory")?;
    engine_state.config_dirs = resolve_paths(&SystemEnv, &CliOverrides::default())
        .map(|(dirs, _warnings)| dirs)
        .unwrap_or_else(|_| NushellConfigDirs::empty());
    install_plugin_dirs(&mut engine_state)?;

    engine_state.add_env_var(
        "config".into(),
        Config::default().into_value(Span::unknown()),
    );
    engine_state.add_env_var(
        "ENV_CONVERSIONS".into(),
        Value::record(record! {}, Span::unknown()),
    );
    gather_parent_env_vars(&mut engine_state, &cwd);

    let mut stack = Stack::new();
    if let Err(err) = convert_env_values(&mut engine_state, &mut stack) {
        report_shell_error(None, &engine_state, &err);
    }

    let lib_dirs = inherited_and_default_lib_dirs(&engine_state);
    install_lib_dirs(&mut engine_state, &lib_dirs)?;
    engine_state.add_env_var(
        "NU_VERSION".into(),
        Value::string(nu_version(), Span::unknown()),
    );
    load_standard_library(&mut engine_state).map_err(|err| anyhow!("load std library: {err}"))?;
    engine_state.generate_nu_constant();

    if with_startup_files {
        load_startup_files(&mut engine_state, &mut stack);
    }
    // `nu`'s REPL seeds these before its first prompt; startup hooks and prompts read them.
    stack.set_last_exit_code(0, Span::unknown());
    stack.add_env_var(
        "CMD_DURATION_MS".into(),
        Value::string("0823", Span::unknown()),
    );
    engine_state.finish_startup();
    Ok((engine_state, stack))
}

/// Register the commands the `nu` binary registers.
fn add_command_context(engine_state: EngineState) -> EngineState {
    let engine_state = nu_cmd_lang::add_default_context(engine_state);
    let engine_state = nu_cmd_plugin::add_plugin_command_context(engine_state);
    let engine_state = nu_command::add_shell_command_context(engine_state);
    let engine_state = nu_cmd_extra::add_extra_command_context(engine_state);
    let engine_state = nu_cli::add_cli_context(engine_state);
    let engine_state = nu_explore::add_explore_context(engine_state);
    nu_tui::add_tui_context(engine_state)
}

/// Load the plugin registry, then the default and the user's `env.nu` and `config.nu`, then the
/// autoload directories, in the order `nu` loads them for a shell that isn't a login shell.
///
/// As in `nu`, an error in one file is reported to stderr and loading goes on, and a panic leaves
/// the default configuration in place.
pub(crate) fn load_startup_files(engine_state: &mut EngineState, stack: &mut Stack) {
    // `catch_unwind` turns a panic inside the closure into an `Err` rather than letting it unwind
    // through the caller. `AssertUnwindSafe` vouches that the state the closure borrows is safe to
    // keep using after a panic, which holds because the config is reset right after one.
    let loaded = catch_unwind(AssertUnwindSafe(|| {
        read_plugin_file(engine_state, None);
        eval_default_prompts(engine_state, stack);
        load_config_file(engine_state, stack, ConfigFileKind::Env);
        load_config_file(engine_state, stack, ConfigFileKind::Config);
        load_autoload_dirs(engine_state, stack);
    }));
    if loaded.is_err() {
        engine_state.set_config(Config::default());
    }
}

/// Evaluate nushell's built-in `env.nu` or `config.nu`, then the user's file if it exists.
fn load_config_file(engine_state: &mut EngineState, stack: &mut Stack, kind: ConfigFileKind) {
    eval_source(
        engine_state,
        stack,
        kind.default().as_bytes(),
        kind.default_path(),
        PipelineData::empty(),
        false,
    );
    if let Err(err) = engine_state.merge_env(stack) {
        report_shell_error(Some(stack), engine_state, &err);
    }

    let (path, startup_kind) = match kind {
        ConfigFileKind::Env => (
            engine_state.config_dirs.env_file.to_path_buf(),
            StartupFileKind::Env,
        ),
        ConfigFileKind::Config => (
            engine_state.config_dirs.config_file.to_path_buf(),
            StartupFileKind::Config,
        ),
    };
    eval_config_contents_with_kind(path, engine_state, stack, false, startup_kind);
}

/// Evaluate the `.nu` files of the vendor autoload directories, then the user's, so user files
/// can override vendor ones. Each directory's files run in file-name order.
fn load_autoload_dirs(engine_state: &mut EngineState, stack: &mut Stack) {
    let config_dirs = &engine_state.config_dirs;
    // Cloned because evaluating a file needs `engine_state` mutably, which these paths borrow.
    let dirs: Vec<PathBuf> = config_dirs
        .vendor_autoload_dirs
        .iter()
        .chain(&config_dirs.user_autoload_dirs)
        // Autoload files are executable configuration, so `nu` skips relative directories.
        .filter(|dir| dir.is_absolute())
        .cloned()
        .collect();

    for dir in dirs {
        for path in autoload_files(&dir) {
            eval_config_contents_with_kind(
                path,
                engine_state,
                stack,
                false,
                StartupFileKind::Autoload,
            );
        }
    }
}

/// The `.nu` files directly in `dir`, sorted by file name. Empty if `dir` can't be read.
fn autoload_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.ends_with(".nu"))
        })
        .map(|entry| entry.path())
        .collect();
    files.sort_unstable();
    files
}

/// `NU_LIB_DIRS` as `nu` sets it at startup: the directories inherited from the environment, then
/// `scripts` in the config directory and `completions` in the data directory.
fn inherited_and_default_lib_dirs(engine_state: &EngineState) -> Vec<String> {
    let mut dirs: Vec<String> = match engine_state.get_env_var("NU_LIB_DIRS") {
        Some(Value::List { vals, .. }) => vals
            .iter()
            .filter_map(|val| val.as_str().ok())
            .map(str::to_string)
            .collect(),
        Some(Value::String { val, .. }) => val
            .split(if cfg!(windows) { ';' } else { ':' })
            .map(str::trim)
            .filter(|dir| !dir.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    };
    let config_dirs = &engine_state.config_dirs;
    for dir in [
        config_dirs.config_home.join("scripts"),
        config_dirs.data_home.join("completions"),
    ] {
        dirs.push(dir.to_string_lossy().into_owned());
    }
    dirs
}

/// Set `$env.NU_LIB_DIRS` and the `$NU_LIB_DIRS` constant to `dirs`.
///
/// # Errors
///
/// Returns an error if the constant can't be added to the engine.
pub(crate) fn install_lib_dirs(engine_state: &mut EngineState, dirs: &[String]) -> Result<()> {
    let list = Value::list(
        dirs.iter()
            .map(|dir| Value::string(dir.as_str(), Span::unknown()))
            .collect(),
        Span::unknown(),
    );
    engine_state.add_env_var("NU_LIB_DIRS".into(), list.clone());
    add_list_constant(engine_state, "$NU_LIB_DIRS", list)
}

/// Set `$env.NU_PLUGIN_DIRS` to an empty list, and the `$NU_PLUGIN_DIRS` constant to `plugins` in
/// the config directory and the directory holding this executable, as `nu` does.
fn install_plugin_dirs(engine_state: &mut EngineState) -> Result<()> {
    engine_state.add_env_var(
        "NU_PLUGIN_DIRS".into(),
        Value::list(Vec::new(), Span::unknown()),
    );
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let dirs = std::iter::once(engine_state.config_dirs.config_home.join("plugins"))
        .chain(exe_dir)
        .map(|dir| Value::string(dir.to_string_lossy(), Span::unknown()))
        .collect();
    add_list_constant(
        engine_state,
        "$NU_PLUGIN_DIRS",
        Value::list(dirs, Span::unknown()),
    )
}

/// Declare the `list<string>` constant `name`, which includes its `$`, with the value `list`.
fn add_list_constant(engine_state: &mut EngineState, name: &str, list: Value) -> Result<()> {
    let mut working_set = StateWorkingSet::new(engine_state);
    let var_id = working_set.add_variable(
        name.as_bytes().to_vec(),
        Span::unknown(),
        Type::List(Box::new(Type::String)),
        false,
    );
    working_set.set_variable_const_val(var_id, list);
    engine_state
        .merge_delta(working_set.render())
        .with_context(|| format!("set {name}"))
}

/// Run what `nu` runs before each prompt: keep the environment the last command left on `stack`,
/// then run the `env_change` and `pre_prompt` hooks. Hook errors are reported to stderr.
pub(crate) fn before_prompt(engine_state: &mut EngineState, stack: &mut Stack) {
    if let Err(err) = engine_state.merge_env(stack) {
        report_shell_error(Some(stack), engine_state, &err);
    }
    // An interrupted command leaves the flag set, which would stop the hooks too.
    engine_state.reset_signals();

    let env_change = engine_state.get_config().hooks.env_change.clone();
    if let Err(err) = eval_env_change_hook(&env_change, engine_state, stack) {
        report_shell_error(Some(stack), engine_state, &err);
    }
    if let Err(err) = eval_pre_prompt_hooks(engine_state, stack) {
        report_shell_error(Some(stack), engine_state, &err);
    }
}

/// Run the `pre_execution` hooks for the command line `source`, as `nu` does once a line is
/// entered. Hook errors are reported to stderr.
pub(crate) fn before_execution(engine_state: &mut EngineState, stack: &mut Stack, source: &str) {
    if let Err(err) = eval_pre_execution_hooks(engine_state, stack, source) {
        report_shell_error(Some(stack), engine_state, &err);
    }
    // Lets `after_execution` tell whether the command set `$env.LAST_EXIT_CODE` itself.
    stack.last_exit_code_written = false;
}

/// Record what `nu` records once a command line finishes: `$env.LAST_EXIT_CODE` is 1 for a
/// failed line and 0 for a line that didn't set it, and `$env.CMD_DURATION_MS` is the time the
/// line took, in milliseconds.
pub(crate) fn after_execution(stack: &mut Stack, duration: Duration, failed: bool) {
    if failed {
        stack.set_last_exit_code(1, Span::unknown());
    } else if !stack.last_exit_code_written {
        stack.set_last_exit_code(0, Span::unknown());
    }
    stack.add_env_var(
        "CMD_DURATION_MS".into(),
        Value::string(duration.as_millis().to_string(), Span::unknown()),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use nu_config::ConfigPath;

    fn test_engine() -> (EngineState, Stack) {
        boot(Arc::new(AtomicBool::new(false)), false).expect("boot engine")
    }

    /// Point the engine's startup files and autoload directories into `dir`.
    fn use_config_dir(engine_state: &mut EngineState, dir: &Path) {
        let config_dirs = &mut engine_state.config_dirs;
        config_dirs.config_home = dir.to_path_buf();
        config_dirs.env_file = ConfigPath::Default(dir.join("env.nu"));
        config_dirs.config_file = ConfigPath::Default(dir.join("config.nu"));
        config_dirs.plugin_file = ConfigPath::Default(dir.join("plugin.msgpackz"));
        config_dirs.vendor_autoload_dirs = vec![dir.join("vendor")];
        config_dirs.user_autoload_dirs = vec![dir.join("autoload")];
    }

    fn write_files(dir: &Path, files: &[(&str, &str)]) {
        for (name, contents) in files {
            let path = dir.join(name);
            fs::create_dir_all(path.parent().expect("file has a parent")).expect("create dir");
            fs::write(path, contents).expect("write file");
        }
    }

    fn env_strings(engine_state: &EngineState, stack: &Stack, name: &str) -> Vec<String> {
        stack
            .get_env_var(engine_state, name)
            .and_then(|val| val.as_list().ok())
            .map(|vals| {
                vals.iter()
                    .filter_map(|val| val.as_str().ok().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    const APPEND_ORDER: &str = "$env.ORDER = ($env.ORDER? | default [] | append";

    #[test]
    fn autoload_files_are_nu_files_in_name_order() {
        let dir = tempfile::tempdir().expect("temp dir");
        write_files(
            dir.path(),
            &[
                ("b.nu", ""),
                ("a.nu", ""),
                ("notes.txt", ""),
                ("c.nu.bak", ""),
            ],
        );

        let files = autoload_files(dir.path());

        assert_eq!(
            files,
            vec![dir.path().join("a.nu"), dir.path().join("b.nu")]
        );
    }

    #[test]
    fn autoload_files_of_missing_dir_is_empty() {
        let dir = tempfile::tempdir().expect("temp dir");

        assert!(autoload_files(&dir.path().join("missing")).is_empty());
    }

    #[test]
    fn lib_dirs_keep_inherited_dirs_before_defaults() {
        let (mut engine_state, _) = test_engine();
        let dir = tempfile::tempdir().expect("temp dir");
        use_config_dir(&mut engine_state, dir.path());
        engine_state.config_dirs.data_home = dir.path().join("data");
        engine_state.add_env_var("NU_LIB_DIRS".into(), Value::test_string(" /one :/two: "));

        let dirs = inherited_and_default_lib_dirs(&engine_state);

        let expected = [
            "/one".into(),
            "/two".into(),
            dir.path().join("scripts").to_string_lossy().into_owned(),
            dir.path()
                .join("data")
                .join("completions")
                .to_string_lossy()
                .into_owned(),
        ];
        assert_eq!(dirs, expected);
    }

    #[test]
    fn startup_files_load_in_nu_order() {
        let (mut engine_state, mut stack) = test_engine();
        let dir = tempfile::tempdir().expect("temp dir");
        use_config_dir(&mut engine_state, dir.path());
        write_files(
            dir.path(),
            &[
                ("env.nu", "$env.ORDER = ['env']"),
                (
                    "config.nu",
                    &format!("{APPEND_ORDER} 'config')\ndef from-config [] {{ 'ok' }}"),
                ),
                ("vendor/z.nu", &format!("{APPEND_ORDER} 'vendor')")),
                ("autoload/b.nu", &format!("{APPEND_ORDER} 'user-b')")),
                ("autoload/a.nu", &format!("{APPEND_ORDER} 'user-a')")),
                ("autoload/skipped.txt", &format!("{APPEND_ORDER} 'txt')")),
            ],
        );

        load_startup_files(&mut engine_state, &mut stack);

        assert_eq!(
            env_strings(&engine_state, &stack, "ORDER"),
            ["env", "config", "vendor", "user-a", "user-b"]
        );
        assert!(engine_state.find_decl(b"from-config", &[]).is_some());
    }

    #[test]
    fn hooks_run_around_each_command_line() {
        let (mut engine_state, mut stack) = test_engine();
        let dir = tempfile::tempdir().expect("temp dir");
        use_config_dir(&mut engine_state, dir.path());
        write_files(
            dir.path(),
            &[(
                "config.nu",
                "$env.config.hooks.pre_prompt = [{|| $env.PROMPTS = ($env.PROMPTS? | default 0) + 1 }]
                 $env.config.hooks.pre_execution = [{ code: 'def lazy-loaded [] { \"ok\" }' }]",
            )],
        );
        load_startup_files(&mut engine_state, &mut stack);
        assert!(engine_state.find_decl(b"lazy-loaded", &[]).is_none());

        before_prompt(&mut engine_state, &mut stack);
        before_execution(&mut engine_state, &mut stack, "lazy-loaded");

        let prompts = stack
            .get_env_var(&engine_state, "PROMPTS")
            .and_then(|val| val.as_int().ok());
        assert_eq!(prompts, Some(1));
        assert!(engine_state.find_decl(b"lazy-loaded", &[]).is_some());
    }

    #[test]
    fn boot_seeds_repl_variables() {
        let (engine_state, stack) = test_engine();

        let duration = stack.get_env_var(&engine_state, "CMD_DURATION_MS");
        let exit_code = stack.get_env_var(&engine_state, "LAST_EXIT_CODE");

        assert_eq!(duration.and_then(|val| val.as_str().ok()), Some("0823"));
        assert_eq!(exit_code.and_then(|val| val.as_int().ok()), Some(0));
    }

    #[test]
    fn after_execution_records_duration_and_exit_code() {
        let (engine_state, mut stack) = test_engine();
        let exit_code = |stack: &Stack| {
            stack
                .get_env_var(&engine_state, "LAST_EXIT_CODE")
                .and_then(|val| val.as_int().ok())
        };

        after_execution(&mut stack, Duration::from_millis(42), true);
        assert_eq!(exit_code(&stack), Some(1));
        let duration = stack.get_env_var(&engine_state, "CMD_DURATION_MS");
        assert_eq!(duration.and_then(|val| val.as_str().ok()), Some("42"));

        stack.last_exit_code_written = false;
        after_execution(&mut stack, Duration::from_millis(1), false);
        assert_eq!(exit_code(&stack), Some(0));

        stack.set_last_exit_code(3, Span::unknown());
        after_execution(&mut stack, Duration::from_millis(1), false);
        assert_eq!(exit_code(&stack), Some(3));
    }

    #[test]
    fn nu_version_is_semver() {
        let version = nu_version();

        let parts: Vec<&str> = version.split('.').collect();
        assert_eq!(parts.len(), 3, "unexpected version {version}");
        assert!(parts.iter().all(|part| part.parse::<u64>().is_ok()));
    }
}
