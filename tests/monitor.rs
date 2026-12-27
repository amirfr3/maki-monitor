//! Loads the plugin through the real `maki-lua` host as a package, the way
//! maki itself would after `maki.pack.add`.

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use maki_agent::ToolOutput;
use maki_agent::tools::ToolRegistry;
use maki_lua::agent_autocmd::HostEvent;
use maki_lua::{ChatItemStatus, PluginHost, PluginPermissions, UiAction};
use serde_json::json;
use tokio::sync::mpsc::UnboundedReceiver;

const MAILBOX_WAIT: Duration = Duration::from_secs(15);
const ITEM_LABEL: &str = "monitor";
const REFUSING_UI: &str = r#"
maki.ui.chat_item = function()
  error("chat_item: 'session_id' is required")
end
maki.ui.status_segment = function()
  error("status_segment: unexpected key")
end
"#;
const EARLY_EXIT: &str = r#"
local jobinfo = maki.fn.jobinfo
local early = true
maki.fn.jobinfo = function(id)
  local info = jobinfo(id)
  if early then
    early = false
    maki.api.exec_autocmds("JobExit", {
      data = { id = id, plugin = "monitor", session_id = info.session, exit_code = 0 },
    })
  end
  info.status = "exited"
  info.exit_code = 0
  return info
end
"#;
const REFUSING_NOTICE: &str = r#"
maki.session.notify = function()
  error("session.notify: permission denied")
end
"#;

/// Every test gets its own temp state and config roots, so the engine never
/// reads the live home directories. A test that wants specific roots sets the
/// env first through `test_roots`.
fn isolate_env() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        if std::env::var_os("MAKI_MONITOR_STATE_ROOT").is_some() {
            return;
        }
        let base = tempfile::TempDir::new().unwrap();
        let root = base.path().to_path_buf();
        std::mem::forget(base);
        let state = root.join("state");
        let config = root.join("config");
        fs::create_dir_all(state.join("watch")).unwrap();
        fs::create_dir_all(config.join("lua")).unwrap();
        unsafe {
            std::env::set_var("MAKI_MONITOR_STATE_ROOT", &state);
            std::env::set_var("MAKI_MONITOR_CONFIG_ROOT", &config);
        }
    });
}

struct Roots {
    state: std::path::PathBuf,
    _tmp: tempfile::TempDir,
}

fn test_roots() -> Roots {
    let tmp = tempfile::TempDir::new().unwrap();
    let state = tmp.path().join("state");
    let config = tmp.path().join("config");
    fs::create_dir_all(state.join("watch")).unwrap();
    fs::create_dir_all(config.join("lua")).unwrap();
    unsafe {
        std::env::set_var("MAKI_MONITOR_STATE_ROOT", &state);
        std::env::set_var("MAKI_MONITOR_CONFIG_ROOT", &config);
    }
    Roots {
        state,
        _tmp: tmp,
    }
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn write_json(path: &Path, value: serde_json::Value) {
    fs::write(path, serde_json::to_string(&value).unwrap()).unwrap();
}

fn fire_focus(host: &PluginHost, sid: &str) {
    host.event_handle().fire(
        Some(&sid),
        HostEvent::SessionFocusChanged {
            previous_session_id: None,
        },
    );
}

fn fire_turn_end(host: &PluginHost, sid: &str, context_size: u32) {
    let usage = maki_providers::TokenUsage::default();
    host.event_handle().fire(
        Some(&sid),
        HostEvent::TurnEnd {
            reason: "end_turn",
            usage: &usage,
            cost: None,
            list_cost: None,
            context_size,
            context_window: 200000,
            num_turns: 1,
        },
    );
}

fn claimed_texts(mailbox: &maki_agent::SessionMailbox) -> Vec<String> {
    mailbox
        .claim_wake()
        .iter()
        .filter_map(|m| m.first_text_content().map(|t| t.to_string()))
        .collect()
}

fn poll_wake_text(mailbox: &maki_agent::SessionMailbox, needle: &str) -> String {
    poll_until("the expected wake never reached the session mailbox", || {
        claimed_texts(mailbox)
            .into_iter()
            .find(|t| t.contains(needle))
    })
}

fn monitor_host() -> (Arc<ToolRegistry>, PluginHost) {
    monitor_host_from(Path::new(env!("CARGO_MANIFEST_DIR")))
}

/// The grants a local pack really runs with: what its own plugin.toml asks
/// for, deny by default the way the pack loader reads a manifest. Loading
/// with `trusted()` would hide a capability the manifest forgot, which is
/// how an exit notification can pass here and fail in the field.
fn manifest_permissions(root: &Path) -> PluginPermissions {
    let manifest =
        fs::read_to_string(root.join("plugin.toml")).expect("plugin.toml should be readable");
    let mut section = "";
    let mut names = Vec::new();
    for line in manifest.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            section = line;
        } else if section == "[permissions]"
            && let Some((key, value)) = line.split_once('=')
            && value.trim() == "true"
        {
            names.push(key.trim());
        }
    }
    PluginPermissions::from_approved(names)
}

fn monitor_host_from(root: &Path) -> (Arc<ToolRegistry>, PluginHost) {
    isolate_env();
    let reg = Arc::new(ToolRegistry::new());
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_package(
        "monitor",
        root,
        manifest_permissions(root),
        Default::default(),
    )
    .unwrap();
    (reg, host)
}

/// This plugin next to a chunk loaded after it, which can stand in for a
/// host. The `TempDir` owns the package.
fn package_with(chunk: &str) -> tempfile::TempDir {
    let package = tempfile::TempDir::new().unwrap();
    fs::create_dir_all(package.path().join("plugin")).unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR"));
    fs::copy(source.join("plugin.toml"), package.path().join("plugin.toml")).unwrap();
    for entry in fs::read_dir(source.join("plugin")).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if name == "zz_after_monitor.lua" {
            continue;
        }
        fs::copy(entry.path(), package.path().join("plugin").join(&name)).unwrap();
    }
    fs::write(package.path().join("plugin/zz_after_monitor.lua"), chunk).unwrap();
    package
}

fn exec_tool(reg: &ToolRegistry, name: &str, input: serde_json::Value) -> Result<String, String> {
    let entry = reg
        .get(name)
        .unwrap_or_else(|| panic!("tool {name} not registered"));
    let inv = entry.tool.parse(&input).expect("parse failed");
    let ctx = maki_agent::tools::test_support::stub_ctx(&maki_agent::AgentMode::Build);
    smol::block_on(async { inv.execute(&ctx).await })
        .output
        .map_or_else(Err, |out| match out {
            ToolOutput::Plain(s) => Ok(s.text),
            other => panic!("unexpected output: {other:?}"),
        })
}

fn poll_until<T>(deadline_msg: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + MAILBOX_WAIT;
    loop {
        if let Some(found) = f() {
            return found;
        }
        assert!(Instant::now() < deadline, "{deadline_msg}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn monitor_plugin_registers_five_tools() {
    let (reg, _host) = monitor_host();
    assert!(reg.has("monitor"), "monitor tool should register");
    assert!(reg.has("monitor_stop"), "monitor_stop tool should register");
    assert!(reg.has("monitor_list"), "monitor_list tool should register");
    assert!(reg.has("monitor_peek"), "monitor_peek tool should register");
    assert!(reg.has("monitor_wait"), "monitor_wait tool should register");
}

#[cfg(unix)]
#[test]
fn monitor_plugin_writes_logs_and_reports_after_exit() {
    let (reg, host) = monitor_host();
    let session = maki_storage::id::MakiId::generate();
    let mailbox = maki_agent::SessionMailbox::register(session);
    let sid = session.to_string();

    let started = exec_tool(
        &reg,
        "monitor",
        json!({ "command": "echo hello; exit 0", "session": sid }),
    )
    .unwrap();
    assert!(started.contains("started:"), "got: {started}");

    let stdout_path = started
        .lines()
        .find_map(|l| l.strip_prefix("stdout: "))
        .unwrap_or_else(|| panic!("expected a stdout log path in: {started}"))
        .to_string();
    let id: u32 = started
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("expected a monitor id in: {started}"));

    poll_until("stdout.log never captured the command's output", || {
        std::fs::read_to_string(&stdout_path)
            .ok()
            .filter(|s| s.contains("hello"))
    });

    let peek = poll_until("monitor_peek never reported the exit", || {
        let peek = exec_tool(&reg, "monitor_peek", json!({ "id": id })).unwrap();
        peek.contains("exited with code 0").then_some(peek)
    });
    assert!(
        peek.contains("hello"),
        "peek should include the tail: {peek}"
    );

    let meta_path = started
        .lines()
        .find_map(|l| l.strip_prefix("meta: "))
        .unwrap_or_else(|| panic!("expected a meta path in: {started}"))
        .to_string();
    let meta = poll_until("on_exit never wrote meta.json with the exit code", || {
        let meta = std::fs::read_to_string(&meta_path).ok()?;
        meta.contains("\"exit_code\":0")
            .then_some(meta)
            .filter(|m| m.contains(&format!("\"id\":{id}")))
    });
    for field in ["\"command\"", "\"pid\"", "\"started\"", "\"finished\""] {
        assert!(
            meta.contains(field),
            "meta.json must keep {field} through the exit rewrite: {meta}"
        );
    }

    poll_until(
        "exit notification never reached the session mailbox",
        || {
            mailbox
                .drain()
                .iter()
                .any(|m| {
                    m.user_text()
                        .is_some_and(|t| t.contains(&format!("[job {id}]")))
                })
                .then_some(String::new())
        },
    );

    let list = exec_tool(&reg, "monitor_list", json!({ "session": sid })).unwrap();
    assert!(
        list.contains(&id.to_string()) && list.contains("exited"),
        "monitor_list should report the exited monitor, got: {list}"
    );

    host.event_handle()
        .end_session(session, maki_lua::SessionEndReason::Shutdown);
    assert!(
        std::path::Path::new(&stdout_path).exists(),
        "SessionEnd must keep monitor logs so callers can collect them after the session ends"
    );
}

#[cfg(unix)]
#[test]
fn exit_notification_survives_a_focus_change() {
    let (reg, host) = monitor_host();
    let session = maki_storage::id::MakiId::generate();
    let mailbox = maki_agent::SessionMailbox::register(session);
    let sid = session.to_string();

    let started = exec_tool(
        &reg,
        "monitor",
        json!({ "command": "sleep 1; exit 0", "session": sid }),
    )
    .unwrap();
    let id: u32 = started
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("expected a monitor id in: {started}"));

    host.event_handle().fire(
        Some(&sid),
        HostEvent::SessionFocusChanged {
            previous_session_id: None,
        },
    );

    poll_until(
        "exit notification never arrived after the focus change",
        || {
            mailbox
                .drain()
                .iter()
                .any(|m| {
                    m.user_text()
                        .is_some_and(|t| t.contains(&format!("[job {id}]")))
                })
                .then_some(String::new())
        },
    );
}

#[test]
fn monitor_wait_requires_a_positive_timeout() {
    let (reg, _host) = monitor_host();
    let entry = reg.get("monitor_wait").unwrap();

    let missing = entry.tool.parse(&json!({ "id": 1 }));
    assert!(
        missing.is_err(),
        "monitor_wait must require timeout_ms in its schema"
    );

    const ZERO_TIMEOUT_ERR: &str = "timeout_ms must be an integer of at least 1";
    let zero = exec_tool(&reg, "monitor_wait", json!({ "id": 1, "timeout_ms": 0 }));
    match zero {
        Ok(text) => assert!(
            text.contains(ZERO_TIMEOUT_ERR),
            "zero timeout should be rejected: {text}"
        ),
        Err(err) => assert!(
            err.contains(ZERO_TIMEOUT_ERR),
            "zero timeout should be rejected: {err}"
        ),
    }
}

#[cfg(unix)]
#[test]
fn monitor_wait_times_out_without_deafening_the_job() {
    let (reg, _host) = monitor_host();
    let session = maki_storage::id::MakiId::generate();
    let mailbox = maki_agent::SessionMailbox::register(session);
    let sid = session.to_string();

    let started = exec_tool(
        &reg,
        "monitor",
        json!({ "command": "sleep 2; exit 0", "session": sid }),
    )
    .unwrap();
    let id: u32 = started
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("expected a monitor id in: {started}"));

    let began = Instant::now();
    let wait = exec_tool(&reg, "monitor_wait", json!({ "id": id, "timeout_ms": 300 })).unwrap();
    assert!(
        wait.contains("still running"),
        "a timed-out park should report the running monitor: {wait}"
    );
    assert!(
        began.elapsed() < Duration::from_secs(1),
        "park ran for {:?}; the 300ms timeout must cap it",
        began.elapsed()
    );

    poll_until(
        "exit notification never arrived after a timed-out park",
        || {
            mailbox
                .drain()
                .iter()
                .any(|m| {
                    m.user_text()
                        .is_some_and(|t| t.contains(&format!("[job {id}]")))
                })
                .then_some(String::new())
        },
    );

    let peek = exec_tool(
        &reg,
        "monitor_wait",
        json!({ "id": id, "timeout_ms": 1000 }),
    )
    .unwrap();
    assert!(
        peek.contains("exited with code 0"),
        "the exited monitor must still answer after a timed-out park: {peek}"
    );
}

#[cfg(unix)]
#[test]
fn monitor_wait_parks_until_exit_and_reports_the_tail() {
    let (reg, _host) = monitor_host();
    let session = maki_storage::id::MakiId::generate();
    let sid = session.to_string();

    let started = exec_tool(
        &reg,
        "monitor",
        json!({ "command": "sleep 0.5; echo done; exit 0", "session": sid }),
    )
    .unwrap();
    let id: u32 = started
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("expected a monitor id in: {started}"));

    let began = Instant::now();
    let wait = exec_tool(
        &reg,
        "monitor_wait",
        json!({ "id": id, "timeout_ms": 30000 }),
    )
    .unwrap();
    assert!(
        began.elapsed() >= Duration::from_millis(300),
        "park returned early after {:?}",
        began.elapsed()
    );
    assert!(
        wait.contains("exited with code 0"),
        "a parked wait should report the exit: {wait}"
    );
    assert!(
        wait.contains("done"),
        "the tail should include the job's output: {wait}"
    );
}

#[cfg(unix)]
#[test]
fn monitor_list_reports_only_its_own_monitors() {
    const NOISE_PLUGIN: &str = r#"
maki.api.register_tool({
  name = "noise_job",
  description = "Spawn an unrelated session job",
  handler = function(input)
    local ok, id = pcall(maki.fn.jobstart, input.command, { scope = { session = input.session } })
    if not ok then
      return { llm_output = tostring(id), is_error = true }
    end
    return "job " .. id
  end,
})
"#;

    let (reg, host) = monitor_host();
    host.load_source_with_opts("noise", NOISE_PLUGIN, Default::default())
        .unwrap();
    let session = maki_storage::id::MakiId::generate();
    let sid = session.to_string();

    let started = exec_tool(
        &reg,
        "monitor",
        json!({ "command": "sleep 30; exit 0", "session": sid }),
    )
    .unwrap();
    let id: u32 = started
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("expected a monitor id in: {started}"));

    let noise = exec_tool(
        &reg,
        "noise_job",
        json!({ "command": "sleep 30", "session": sid }),
    )
    .unwrap();
    let noise_id: u32 = noise
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("expected a job id in: {noise}"));

    let list = exec_tool(&reg, "monitor_list", json!({ "session": sid })).unwrap();
    assert!(
        list.contains(&format!("monitor {id}")) || list.contains(&format!("  {id}  ")),
        "monitor_list should report its own monitor, got: {list}"
    );
    let noise_row = format!("  {noise_id}  ");
    assert!(
        !list.lines().any(|line| line.starts_with(&noise_row)),
        "monitor_list must not report the unrelated job {noise_id}, got: {list}"
    );

    exec_tool(&reg, "monitor_stop", json!({ "id": id })).unwrap();
    host.event_handle()
        .end_session(session, maki_lua::SessionEndReason::Shutdown);
}

#[cfg(unix)]
#[test]
fn monitor_peek_tails_logs_larger_than_the_tail_window() {
    let (reg, _host) = monitor_host();
    let session = maki_storage::id::MakiId::generate();
    let sid = session.to_string();

    let started = exec_tool(
        &reg,
        "monitor",
        json!({ "command": "yes overflow | head -c 400000", "session": sid }),
    )
    .unwrap();
    let id: u32 = started
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("expected a monitor id in: {started}"));

    let peek = poll_until("monitor_peek never tailed the large log", || {
        let peek = exec_tool(&reg, "monitor_peek", json!({ "id": id })).unwrap();
        peek.contains("--- stdout tail ---").then_some(peek)
    });
    assert!(
        peek.contains("overflow"),
        "the tail of a 400KB log must survive, got: {peek}"
    );
    assert!(
        !peek.contains("(no output captured)"),
        "a large log is not a missing log, got: {peek}"
    );
}

#[cfg(unix)]
#[test]
fn monitor_peek_bounds_a_huge_tail_line() {
    let (reg, _host) = monitor_host();
    let session = maki_storage::id::MakiId::generate();
    let sid = session.to_string();

    let started = exec_tool(
        &reg,
        "monitor",
        json!({
            "command": "head -c 400000 /dev/zero | tr '\\000' x",
            "session": sid,
            "tail": 5,
        }),
    )
    .unwrap();
    let id = monitor_id_of(&started);

    let peek = poll_until("monitor_peek never reported the exit", || {
        let peek = exec_tool(&reg, "monitor_peek", json!({ "id": id })).unwrap();
        peek.contains("exited with code 0").then_some(peek)
    });
    assert!(
        peek.len() < 400000,
        "the tail must not carry a whole huge line, got {} bytes",
        peek.len()
    );
}

fn monitor_id_of(started: &str) -> u32 {
    started
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("expected a monitor id in: {started}"))
}

fn next_chat_item(
    ui: &mut UnboundedReceiver<UiAction>,
    want: ChatItemStatus,
    item_id: &str,
) -> Option<maki_lua::ChatItem> {
    while let Ok(action) = ui.try_recv() {
        if let UiAction::ChatItem { item, .. } = action
            && item.status == want
            && item.id.as_ref() == item_id
        {
            return Some(item);
        }
    }
    None
}

fn segment_texts(host: &PluginHost) -> Vec<String> {
    host.hint_reader()
        .load_full()
        .segments
        .iter()
        .map(|entry| entry.text.clone())
        .collect()
}

#[cfg(unix)]
#[test]
fn a_monitor_run_lands_in_the_transcript_and_status_bar() {
    let (reg, mut host) = monitor_host();
    let mut ui = host.take_ui_action_rx().expect("ui receiver");
    let session = maki_storage::id::MakiId::generate();
    let sid = session.to_string();
    host.event_handle().fire(
        Some(&sid),
        HostEvent::SessionFocusChanged {
            previous_session_id: None,
        },
    );

    let started = exec_tool(
        &reg,
        "monitor",
        json!({ "command": "sleep 2; exit 0", "session": sid }),
    )
    .unwrap();
    let id = monitor_id_of(&started);
    let item_id = format!("monitor:monitor-{id}");

    poll_until("the running chat item never reached the UI", || {
        next_chat_item(&mut ui, ChatItemStatus::Running, &item_id)
    });
    poll_until("the live count never reached the status bar", || {
        segment_texts(&host)
            .iter()
            .any(|text| text == "1 monitor running")
            .then_some(String::new())
    });

    let closed = poll_until("the done chat item never reached the UI", || {
        next_chat_item(&mut ui, ChatItemStatus::Done, &item_id)
    });
    assert!(
        closed
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("exited with code 0")),
        "the closed item should carry the exit: {:?}",
        closed.detail
    );
    assert_eq!(
        closed.label.as_ref(),
        ITEM_LABEL,
        "the closing call must carry the label: it creates the row whenever the running one never reached the transcript"
    );
    poll_until("the segment never left the status bar", || {
        segment_texts(&host).is_empty().then_some(String::new())
    });
}

/// The host refuses a blank title, so a description the model left empty
/// falls back to the command instead of costing the job its row.
#[cfg(unix)]
#[test]
fn a_blank_description_still_titles_the_row_with_the_command() {
    let (reg, mut host) = monitor_host();
    let mut ui = host.take_ui_action_rx().expect("ui receiver");
    let session = maki_storage::id::MakiId::generate();
    let sid = session.to_string();
    let command = "sleep 0.3; exit 0";

    let started = exec_tool(
        &reg,
        "monitor",
        json!({ "command": command, "description": "  ", "session": sid }),
    )
    .unwrap();
    let id = monitor_id_of(&started);
    let item_id = format!("monitor:monitor-{id}");

    let running = poll_until("a blank description cost the job its row", || {
        next_chat_item(&mut ui, ChatItemStatus::Running, &item_id)
    });
    assert_eq!(running.title, command);

    let closed = poll_until("a blank description cost the closed row too", || {
        next_chat_item(&mut ui, ChatItemStatus::Done, &item_id)
    });
    assert_eq!(closed.title, command);

    host.event_handle()
        .end_session(session, maki_lua::SessionEndReason::Shutdown);
}

/// A host on another UI contract refuses the row and the segment for a job
/// that is already running, so neither refusal may fail the tool or take the
/// exit notification down with it.
#[cfg(unix)]
#[test]
fn a_refusing_host_still_reports_the_monitor_and_its_exit() {
    let package = package_with(REFUSING_UI);
    let (reg, host) = monitor_host_from(package.path());
    let session = maki_storage::id::MakiId::generate();
    let mailbox = maki_agent::SessionMailbox::register(session);
    let sid = session.to_string();

    let started = exec_tool(
        &reg,
        "monitor",
        json!({ "command": "sleep 0.3; exit 0", "session": sid }),
    )
    .unwrap();
    assert!(started.contains("started:"), "got: {started}");
    let id = monitor_id_of(&started);

    poll_until(
        "the exit notification never reached the session mailbox",
        || {
            mailbox
                .drain()
                .iter()
                .any(|m| {
                    m.user_text()
                        .is_some_and(|t| t.contains(&format!("[job {id}]")))
                })
                .then_some(String::new())
        },
    );

    host.event_handle()
        .end_session(session, maki_lua::SessionEndReason::Shutdown);
}

/// A job that exits at once has its exit delivered while the handler that
/// started it is still short of its record, too early for the exit handler
/// to find. The chunk stands in for that host: the first look at the job
/// arrives with the exit already fired and the job already booked as exited.
#[cfg(unix)]
#[test]
fn an_exit_outrunning_its_record_is_still_reported() {
    let package = package_with(EARLY_EXIT);
    let (reg, host) = monitor_host_from(package.path());
    let session = maki_storage::id::MakiId::generate();
    let mailbox = maki_agent::SessionMailbox::register(session);
    let sid = session.to_string();

    let started = exec_tool(
        &reg,
        "monitor",
        json!({ "command": "sleep 30", "session": sid }),
    )
    .unwrap();
    let id = monitor_id_of(&started);
    let meta_path = started
        .lines()
        .find_map(|l| l.strip_prefix("meta: "))
        .unwrap()
        .to_string();

    let meta = fs::read_to_string(&meta_path).unwrap();
    assert!(
        meta.contains("\"exit_code\":0"),
        "the call that started the job must already record its exit: {meta}"
    );
    poll_until(
        "the exit notification never reached the session mailbox",
        || {
            mailbox
                .drain()
                .iter()
                .any(|m| {
                    m.user_text()
                        .is_some_and(|t| t.contains(&format!("[job {id}]")))
                })
                .then_some(String::new())
        },
    );

    host.event_handle()
        .end_session(session, maki_lua::SessionEndReason::Shutdown);
}

/// A host without the grant refuses the exit notice. The record still closes
/// and the row still lands, and the call that started the job still succeeds:
/// an exit at once is finalized inside that call.
#[cfg(unix)]
#[test]
fn a_refused_exit_notice_still_closes_the_monitor() {
    let package = package_with(&format!("{EARLY_EXIT}{REFUSING_NOTICE}"));
    let (reg, mut host) = monitor_host_from(package.path());
    let mut ui = host.take_ui_action_rx().expect("ui receiver");
    let session = maki_storage::id::MakiId::generate();
    let sid = session.to_string();

    let started = exec_tool(
        &reg,
        "monitor",
        json!({ "command": "sleep 30", "session": sid }),
    )
    .expect("a refused notice must not fail the call that started the job");
    let id = monitor_id_of(&started);
    let item_id = format!("monitor:monitor-{id}");

    let closed = poll_until("a refused notice cost the monitor its closed row", || {
        next_chat_item(&mut ui, ChatItemStatus::Done, &item_id)
    });
    assert!(
        closed
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("exited with code 0")),
        "the closed row should carry the exit: {:?}",
        closed.detail
    );
    poll_until(
        "a refused notice left the monitor in the status bar",
        || segment_texts(&host).is_empty().then_some(String::new()),
    );

    host.event_handle()
        .end_session(session, maki_lua::SessionEndReason::Shutdown);
}

#[cfg(unix)]
#[test]
fn a_stopped_monitor_closes_quietly() {
    let (reg, mut host) = monitor_host();
    let mut ui = host.take_ui_action_rx().expect("ui receiver");
    let session = maki_storage::id::MakiId::generate();
    let mailbox = maki_agent::SessionMailbox::register(session);
    let sid = session.to_string();

    let started = exec_tool(
        &reg,
        "monitor",
        json!({ "command": "sleep 30", "session": sid }),
    )
    .unwrap();
    let id = monitor_id_of(&started);
    let item_id = format!("monitor:monitor-{id}");

    exec_tool(&reg, "monitor_stop", json!({ "id": id })).unwrap();

    let closed = poll_until("a stopped monitor must close its item", || {
        next_chat_item(&mut ui, ChatItemStatus::Failed, &item_id)
    });
    assert_eq!(closed.detail.as_deref(), Some("killed"));

    let meta_path = started
        .lines()
        .find_map(|l| l.strip_prefix("meta: "))
        .unwrap()
        .to_string();
    poll_until("a stop must record the kill in meta.json", || {
        std::fs::read_to_string(&meta_path)
            .ok()
            .filter(|m| m.contains("\"exit_code\":-1"))
    });
    assert!(
        !mailbox.drain().iter().any(|m| m
            .user_text()
            .is_some_and(|t| t.contains(&format!("[job {id}]")))),
        "a stop the agent asked for must not wake the session"
    );

    host.event_handle()
        .end_session(session, maki_lua::SessionEndReason::Shutdown);
}

#[cfg(unix)]
#[test]
fn exit_while_unloaded_is_finalized_on_reload() {
    let (reg, host) = monitor_host();
    let session = maki_storage::id::MakiId::generate();
    let mailbox = maki_agent::SessionMailbox::register(session);
    let sid = session.to_string();

    let started = exec_tool(
        &reg,
        "monitor",
        json!({ "command": "sleep 0.2; exit 0", "session": sid }),
    )
    .unwrap();
    let id = monitor_id_of(&started);

    host.unload("monitor").unwrap();
    std::thread::sleep(Duration::from_millis(600));
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    host.load_package(
        "monitor",
        root,
        PluginPermissions::trusted(),
        Default::default(),
    )
    .unwrap();

    poll_until(
        "an exit while unloaded must still notify after the reload",
        || {
            mailbox
                .drain()
                .iter()
                .any(|m| {
                    m.user_text()
                        .is_some_and(|t| t.contains(&format!("[job {id}]")))
                })
                .then_some(String::new())
        },
    );

    host.event_handle()
        .end_session(session, maki_lua::SessionEndReason::Shutdown);
}


const PROBE_ENGINE: &str = r#"
maki.api.register_tool({
  name = "probe_engine",
  kind = "execute",
  description = "Test probe over the watch engine.",
  schema = {
    type = "object",
    properties = {
      op = { type = "string" },
      session = { type = "string" },
      key = { type = "string" },
      summary = { type = "string" },
      wake = { type = "boolean" },
      notify = { type = "boolean" },
    },
  },
  handler = function(input)
    if input.op == "emit" then
      engine.emit(input.session, {
        key = input.key or "probe",
        summary = input.summary or "probe notice",
        wake = input.wake ~= false,
        notify = input.notify ~= false,
      })
      return { llm_output = "ok" }
    elseif input.op == "release" then
      return { llm_output = tostring(engine.release(input.key)) }
    elseif input.op == "status" then
      local encoded = maki.json.encode(engine.status())
      return { llm_output = encoded or "nil" }
    elseif input.op == "rearm" then
      local ok, err = pcall(engine.request_rearm, true)
      return { llm_output = tostring(ok) .. "|" .. tostring(err)
        .. "|" .. tostring(engine.last_error()) }
    elseif input.op == "records" then
      local recs, torn = adapters.records(adapters.now(), false)
      local out = { "n=" .. #recs, "torn=" .. tostring(torn) }
      for _, r in ipairs(recs) do
        out[#out + 1] = r.key .. "/" .. tostring(r.owner_session)
          .. "/" .. tostring(r.source)
      end
      return { llm_output = table.concat(out, ";") }
    elseif input.op == "check" then
      local ok, err = pcall(engine.request, input.session, true)
      return { llm_output = tostring(ok) .. "|" .. tostring(err)
        .. "|" .. engine.debug_last() .. "|err=" .. tostring(engine.last_error()) }
    end
    return { llm_output = "unknown op" }
  end,
})
"#;

#[test]
fn engine_registers_status_and_release_commands() {
    let (_reg, host) = monitor_host();
    let names: Vec<String> = host
        .command_reader()
        .load()
        .commands
        .iter()
        .map(|c| c.name.to_string())
        .collect();
    assert!(
        names.iter().any(|n| n == "/monitor-status"),
        "commands: {names:?}"
    );
    assert!(
        names.iter().any(|n| n == "/monitor-release"),
        "commands: {names:?}"
    );
}

#[test]
fn a_future_next_at_watch_waits_for_its_deadline() {
    let roots = test_roots();
    let (_reg, host) = monitor_host();
    let session = maki_storage::id::MakiId::generate();
    let mailbox = maki_agent::SessionMailbox::register(session);
    let sid = session.to_string();
    let now = now_unix();
    write_json(
        &roots.state.join("watch/soon.json"),
        json!({
            "key": "soon",
            "owner_session": sid,
            "next_at": now + 2,
            "summary": "soon deadline",
            "wake": true,
        }),
    );

    fire_focus(&host, &sid);
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        mailbox.claim_wake().is_empty(),
        "a future next_at must not wake before its deadline"
    );

    let text = poll_wake_text(&mailbox, "soon deadline");
    assert!(text.contains("soon deadline"), "got: {text}");
    host.event_handle()
        .end_session(session, maki_lua::SessionEndReason::Shutdown);
}

#[test]
fn another_sessions_turn_does_not_wake_or_shift_the_owner() {
    let roots = test_roots();
    let (_reg, host) = monitor_host();
    let session_a = maki_storage::id::MakiId::generate();
    let session_b = maki_storage::id::MakiId::generate();
    let sid_a = session_a.to_string();
    let sid_b = session_b.to_string();
    let mb_a = maki_agent::SessionMailbox::register(session_a);
    let mb_b = maki_agent::SessionMailbox::register(session_b);
    let now = now_unix();
    write_json(
        &roots.state.join("watch/a.json"),
        json!({
            "key": "a-watch",
            "owner_session": sid_a,
            "next_at": now + 2,
            "summary": "for session a",
        }),
    );

    fire_focus(&host, &sid_a);
    fire_turn_end(&host, &sid_b, 1000);
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        mb_b.claim_wake().is_empty(),
        "B must not be woken for A's watch"
    );
    assert!(
        mb_a.claim_wake().is_empty(),
        "B's turn end must not wake A early"
    );

    let text = poll_wake_text(&mb_a, "for session a");
    assert!(text.contains("for session a"), "got: {text}");
    host.event_handle()
        .end_session(session_a, maki_lua::SessionEndReason::Shutdown);
    host.event_handle()
        .end_session(session_b, maki_lua::SessionEndReason::Shutdown);
}

#[test]
fn a_blocked_watch_wakes_when_its_quiet_until_lapses() {
    let roots = test_roots();
    let (_reg, host) = monitor_host();
    let session = maki_storage::id::MakiId::generate();
    let mailbox = maki_agent::SessionMailbox::register(session);
    let sid = session.to_string();
    let now = now_unix();
    write_json(
        &roots.state.join("watch/quiet.json"),
        json!({
            "key": "quiet-watch",
            "owner_session": sid,
            "quiet_until": now + 2,
            "summary": "quiet watch lapsed",
        }),
    );

    fire_focus(&host, &sid);
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        mailbox.claim_wake().is_empty(),
        "a blocked watch must stay quiet before its deadline"
    );

    let text = poll_wake_text(&mailbox, "quiet watch lapsed");
    assert!(text.contains("quiet watch lapsed"), "got: {text}");
    host.event_handle()
        .end_session(session, maki_lua::SessionEndReason::Shutdown);
}



#[test]
fn releasing_a_watch_through_the_engine_stops_its_wake() {
    let roots = test_roots();
    let package = package_with(PROBE_ENGINE);
    let (reg, host) = monitor_host_from(package.path());
    let session = maki_storage::id::MakiId::generate();
    let mailbox = maki_agent::SessionMailbox::register(session);
    let sid = session.to_string();
    let now = now_unix();
    let path = roots.state.join("watch/rel.json");
    write_json(
        &path,
        json!({
            "key": "rel-watch",
            "owner_session": sid,
            "updated": now,
            "summary": "release me",
        }),
    );

    let out = exec_tool(&reg, "probe_engine", json!({ "op": "release", "key": "rel-watch" }))
        .unwrap();
    assert!(out.contains("true"), "got: {out}");
    let raw = fs::read_to_string(&path).unwrap();
    assert!(raw.contains("\"released\":true"), "got: {raw}");

    fire_focus(&host, &sid);
    std::thread::sleep(Duration::from_millis(400));
    assert!(
        mailbox.claim_wake().is_empty(),
        "a released watch must not wake"
    );
    host.event_handle()
        .end_session(session, maki_lua::SessionEndReason::Shutdown);
}

#[test]
fn engine_status_lists_watch_rows() {
    let roots = test_roots();
    let package = package_with(PROBE_ENGINE);
    let (reg, _host) = monitor_host_from(package.path());
    let session = maki_storage::id::MakiId::generate();
    let sid = session.to_string();
    let now = now_unix();
    write_json(
        &roots.state.join("watch/s.json"),
        json!({
            "key": "s-watch",
            "owner_session": sid,
            "next_at": now + 120,
            "signature": "sig-x",
            "summary": "s",
        }),
    );

    let out = exec_tool(&reg, "probe_engine", json!({ "op": "status" })).unwrap();
    assert!(out.contains("\"key\":\"s-watch\""), "got: {out}");
    assert!(out.contains("\"kind\":\"state\""), "got: {out}");
    assert!(out.contains("\"active\":true"), "got: {out}");
    assert!(out.contains("\"signature\":\"sig-x\""), "got: {out}");
    assert!(out.contains("\"next_in\":"), "got: {out}");
}

#[test]
fn emit_honors_notify_and_wake_flags() {
    let _roots = test_roots();
    let package = package_with(PROBE_ENGINE);
    let (reg, host) = monitor_host_from(package.path());
    let session = maki_storage::id::MakiId::generate();
    let mailbox = maki_agent::SessionMailbox::register(session);
    let sid = session.to_string();

    exec_tool(
        &reg,
        "probe_engine",
        json!({ "op": "emit", "session": sid, "summary": "wake notice" }),
    )
    .unwrap();
    poll_wake_text(&mailbox, "wake notice");

    exec_tool(
        &reg,
        "probe_engine",
        json!({ "op": "emit", "session": sid, "summary": "quiet notice", "wake": false }),
    )
    .unwrap();
    poll_until("the quiet notice never reached the mailbox", || {
        mailbox
            .drain()
            .iter()
            .any(|m| m.first_text_content().is_some_and(|t| t.contains("quiet notice")))
            .then_some(String::new())
    });
    assert!(
        mailbox.claim_wake().is_empty(),
        "wake=false must not start a turn"
    );

    exec_tool(
        &reg,
        "probe_engine",
        json!({ "op": "emit", "session": sid, "summary": "suppressed notice", "notify": false }),
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        mailbox.drain().is_empty(),
        "notify=false must deliver nothing"
    );
    host.event_handle()
        .end_session(session, maki_lua::SessionEndReason::Shutdown);
}









#[test]
fn engine_registers_generic_commands_only() {
    let (reg, host) = monitor_host();
    let names: Vec<String> = host
        .command_reader()
        .load()
        .commands
        .iter()
        .map(|c| c.name.to_string())
        .collect();
    assert!(names.iter().any(|n| n == "/monitor-status"), "{names:?}");
    assert!(names.iter().any(|n| n == "/monitor-release"), "{names:?}");
    for absent in ["/matrix-release", "/supervisor", "/supervisor-stop"] {
        assert!(
            !names.iter().any(|n| n == absent),
            "{absent} must live in a domain plugin: {names:?}"
        );
    }
    for absent in ["matrix_session", "supervisor_session", "supervisor_judge"] {
        assert!(!reg.has(absent), "{absent} must live in a domain plugin");
    }
}

#[test]
fn a_source_slot_record_renders_and_wakes_the_owner() {
    let _roots = test_roots();
    let session = maki_storage::id::MakiId::generate();
    let sid = session.to_string();
    let chunk = format!(
        r#"
local sid = "{sid}"
maki.api.set_slot("monitor.watch_sources", function(prev, now, on_load)
  local out = prev(now, on_load)
  out[#out + 1] = {{
    key = "slot:1",
    source = "demo",
    kind = "state",
    owner_session = sid,
    interval = 300,
    active = true,
    done = false,
    released = false,
    quiet_until = 0,
    retry_not_before = 0,
    signature = "sig-1",
    notable = true,
    summary = "plain summary",
    wake = true,
    timer_cadence = true,
    next_at = 0,
    render_due = function(records, at)
      return "slot render:" .. #records .. ":" .. records[1].key
    end,
  }}
  return out
end)
"#
    );
    let package = package_with(&chunk);
    let (_reg, host) = monitor_host_from(package.path());
    let mailbox = maki_agent::SessionMailbox::register(session);

    fire_focus(&host, &sid);
    let text = poll_wake_text(&mailbox, "slot render:");
    assert!(text.contains("slot render:1:slot:1"), "got: {text}");
    host.event_handle()
        .end_session(session, maki_lua::SessionEndReason::Shutdown);
}

#[test]
fn turn_end_slot_suppresses_one_session_only() {
    let roots = test_roots();
    let session_a = maki_storage::id::MakiId::generate();
    let session_b = maki_storage::id::MakiId::generate();
    let sid_a = session_a.to_string();
    let sid_b = session_b.to_string();
    let chunk = format!(
        r#"
local suppressed = "{sid_a}"
maki.api.set_slot("monitor.turn_end", function(prev, data)
  if data.session_id == suppressed then
    return true
  end
  return prev(data)
end)
"#
    );
    let package = package_with(&chunk);
    let (_reg, host) = monitor_host_from(package.path());
    let mb_a = maki_agent::SessionMailbox::register(session_a);
    let mb_b = maki_agent::SessionMailbox::register(session_b);
    let now = now_unix();
    write_json(
        &roots.state.join("watch/a.json"),
        json!({ "key": "a-watch", "owner_session": sid_a, "updated": now, "summary": "suppressed watch" }),
    );
    write_json(
        &roots.state.join("watch/b.json"),
        json!({ "key": "b-watch", "owner_session": sid_b, "updated": now, "summary": "other watch" }),
    );

    fire_turn_end(&host, &sid_a, 1000);
    std::thread::sleep(Duration::from_millis(400));
    assert!(
        mb_a.claim_wake().is_empty(),
        "the turn_end slot must suppress session A"
    );
    fire_turn_end(&host, &sid_b, 1000);
    let text = poll_wake_text(&mb_b, "other watch");
    assert!(text.contains("other watch"), "got: {text}");
    host.event_handle()
        .end_session(session_a, maki_lua::SessionEndReason::Shutdown);
    host.event_handle()
        .end_session(session_b, maki_lua::SessionEndReason::Shutdown);
}

#[test]
fn monitor_release_calls_the_source_release_callback() {
    let _roots = test_roots();
    let session = maki_storage::id::MakiId::generate();
    let sid = session.to_string();
    let chunk = format!(
        r#"
local sid = "{sid}"
local released = {{}}
maki.api.set_slot("monitor.watch_sources", function(prev, now, on_load)
  local out = prev(now, on_load)
  out[#out + 1] = {{
    key = "slot:rel",
    source = "demo",
    kind = "state",
    owner_session = sid,
    interval = 300,
    active = true,
    done = false,
    released = false,
    quiet_until = 0,
    retry_not_before = 0,
    signature = "sig-rel",
    notable = true,
    summary = "releasable",
    wake = true,
    timer_cadence = true,
    next_at = 0,
    release = function(key)
      released[key] = true
      return true
    end,
  }}
  return out
end)
maki.api.register_tool({{
  name = "probe_slot",
  kind = "execute",
  description = "Probe the slot release callback.",
  schema = {{ type = "object", properties = {{
    op = {{ type = "string" }},
    key = {{ type = "string" }},
  }} }},
  handler = function(input)
    if input.op == "release" then
      return {{ llm_output = tostring(engine.release(input.key)) }}
    end
    return {{ llm_output = tostring(released["slot:rel"]) }}
  end,
}})
"#
    );
    let package = package_with(&chunk);
    let (reg, host) = monitor_host_from(package.path());

    let out = exec_tool(&reg, "probe_slot", json!({ "op": "release", "key": "slot:rel" })).unwrap();
    assert!(out.contains("true"), "got: {out}");
    let flag = exec_tool(&reg, "probe_slot", json!({ "op": "released" })).unwrap();
    assert!(flag.contains("true"), "got: {flag}");

    let unknown = exec_tool(&reg, "probe_slot", json!({ "op": "release", "key": "nope" })).unwrap();
    assert!(unknown.contains("false"), "got: {unknown}");
    host.event_handle()
        .end_session(session, maki_lua::SessionEndReason::Shutdown);
}


/// A fractional `updated` (the matrix and supervisor scripts write float
/// timestamps) must not hand a fractional millisecond count to `defer_fn`,
/// which rejects it and leaves the timer unarmed.
#[test]
fn a_fractional_updated_still_arms_the_timer() {
    let roots = test_roots();
    let (_reg, host) = monitor_host();
    let session = maki_storage::id::MakiId::generate();
    let mailbox = maki_agent::SessionMailbox::register(session);
    let sid = session.to_string();
    let now = now_unix();
    write_json(
        &roots.state.join("watch/stale.json"),
        json!({
            "key": "stale-soon",
            "owner_session": sid,
            "updated": (now as f64) - 898.4,
            "interval": 300,
            "summary": "stale soon watch",
        }),
    );

    fire_focus(&host, &sid);
    let text = poll_wake_text(&mailbox, "stale soon watch");
    assert!(text.contains("stale soon watch"), "got: {text}");
    host.event_handle()
        .end_session(session, maki_lua::SessionEndReason::Shutdown);
}
