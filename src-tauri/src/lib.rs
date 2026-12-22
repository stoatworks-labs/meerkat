//! The desktop app: the engine behind a handful of Tauri commands.
//!
//! Everything a camera needs (sockets bound to an interface, broadcasts,
//! unicast sweeps) happens here in Rust; the webview only draws. A scan
//! streams `meerkat://event` events as cameras land, so the table fills in
//! while it runs.
//!
//! Demo mode swaps the engine for one sandboxed onto the built-in simulator
//! (`meerkat-sim`): eight pretend cameras on loopback, every protocol answered,
//! nothing sent to the network. Start with `MEERKAT_DEMO=1` or `--demo`, or
//! flip it from the sidebar.
//!
//! A firmware install streams `meerkat://install` events (`{ id, stage }`)
//! while it runs. The file itself crosses the IPC boundary once, as the raw
//! body of `firmware_stage`, and waits here until `firmware_install` takes it.

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use meerkat_core::driver::MAX_FIRMWARE;
use meerkat_core::http::Bytes;
use meerkat_core::{Alias, Camera, Catalog, Credentials, DriverInfo, Engine, Event, FirmwareCheck, FirmwareFile, InstallReport, InstallStage, LocalIface, NetConfig, ScanRequest, ScanSummary, WriteOutcome};
use serde::Serialize;
use tauri::ipc::{InvokeBody, Request};
use tauri::{AppHandle, Builder, Emitter, Manager, RunEvent, Runtime, State};
use tauri_plugin_opener::OpenerExt;

const EVENT: &str = "meerkat://event";
const INSTALL: &str = "meerkat://install";

struct AppState {
    engine: Mutex<Arc<Engine>>,
    /// The simulator behind the engine in demo mode; dropped (and stopped)
    /// when demo mode is switched off.
    sim: Mutex<Option<meerkat_sim::Sim>>,
    /// The firmware file the webview sent last, until an install takes it.
    staged: Mutex<Option<Staged>>,
}

struct Staged {
    token: String,
    data: Bytes,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StagedFile {
    token: String,
    size: usize,
}

#[derive(Clone, Serialize)]
struct InstallEvent {
    id: String,
    stage: InstallStage,
}

impl AppState {
    fn engine(&self) -> Arc<Engine> {
        self.engine.lock().unwrap().clone()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AppInfo {
    version: &'static str,
    demo: bool,
    platform: &'static str,
}

fn info(state: &AppState) -> AppInfo {
    AppInfo { version: env!("CARGO_PKG_VERSION"), demo: state.engine().is_sandboxed(), platform: std::env::consts::OS }
}

#[tauri::command]
fn app_info(state: State<AppState>) -> AppInfo {
    info(&state)
}

/// Switch between the real network and the simulator. Clears the table:
/// the two never mix.
#[tauri::command]
async fn set_demo(state: State<'_, AppState>, on: bool) -> Result<AppInfo, String> {
    if state.engine().is_running() {
        return Err("stop the scan first".into());
    }
    if on == state.engine().is_sandboxed() {
        return Ok(info(&state));
    }
    // The real engine is the only record of the addresses it added.
    if on && !state.engine().aliases().is_empty() {
        return Err("remove the temporary addresses first".into());
    }
    if on {
        let sim = meerkat_sim::Sim::start(meerkat_sim::demo_cameras()).await.map_err(|e| format!("could not start the simulator: {e}"))?;
        *state.engine.lock().unwrap() = Arc::new(Engine::sandboxed(meerkat_drivers::all(), meerkat_drivers::catalog(), sim.sandbox()));
        *state.sim.lock().unwrap() = Some(sim);
    } else {
        *state.engine.lock().unwrap() = Arc::new(Engine::new(meerkat_drivers::all(), meerkat_drivers::catalog()));
        *state.sim.lock().unwrap() = None;
    }
    Ok(info(&state))
}

#[tauri::command]
fn interfaces(state: State<AppState>) -> Result<Vec<LocalIface>, String> {
    state.engine().interfaces()
}

#[tauri::command]
fn drivers(state: State<AppState>) -> Vec<DriverInfo> {
    state.engine().drivers()
}

/// The factory logins and firmware links, whole: the UI fetches them once and
/// shows the rows each camera's `catalog` names.
#[tauri::command]
fn catalog(state: State<AppState>) -> Catalog {
    state.engine().catalog()
}

#[tauri::command]
fn cameras(state: State<AppState>) -> Vec<Camera> {
    state.engine().cameras()
}

/// Run a scan to the end. Cameras and log lines arrive as events meanwhile;
/// the summary is the return value (and the last event).
#[tauri::command]
async fn scan<R: Runtime>(app: AppHandle<R>, state: State<'_, AppState>, req: ScanRequest) -> Result<ScanSummary, String> {
    let engine = state.engine();
    engine
        .scan(req, move |e: Event| {
            let _ = app.emit(EVENT, &e);
        })
        .await
}

#[tauri::command]
fn stop_scan(state: State<AppState>) {
    state.engine().cancel();
}

#[tauri::command]
fn forget(state: State<AppState>, id: String) {
    state.engine().forget(&id);
}

#[tauri::command]
fn clear(state: State<AppState>) -> Result<(), String> {
    let e = state.engine();
    if e.is_running() {
        return Err("stop the scan first".into());
    }
    e.clear();
    Ok(())
}

#[tauri::command]
async fn read_network(state: State<'_, AppState>, id: String, creds: Option<Credentials>) -> Result<NetConfig, String> {
    state.engine().read_network(&id, creds).await
}

#[tauri::command]
async fn write_network(state: State<'_, AppState>, id: String, cfg: NetConfig, creds: Option<Credentials>) -> Result<WriteOutcome, String> {
    state.engine().write_network(&id, cfg, creds).await
}

/// After a write: look for the camera at its new address (keyed by MAC, so
/// it keeps its row). `None` means it did not answer within the time.
#[tauri::command]
async fn verify<R: Runtime>(app: AppHandle<R>, state: State<'_, AppState>, id: String, outcome: WriteOutcome, timeout_secs: Option<u64>) -> Result<Option<Camera>, String> {
    let engine = state.engine();
    let wait = Duration::from_millis(outcome.settle_ms) + Duration::from_secs(timeout_secs.unwrap_or(45));
    engine
        .verify(&id, &outcome, wait, move |e: Event| {
            if matches!(e, Event::Camera { .. }) {
                let _ = app.emit(EVENT, &e);
            }
        })
        .await
}

/// Ask a camera what firmware it runs and whether it takes a file over the
/// protocol that would send it. Reads only.
#[tauri::command]
async fn firmware_check(state: State<'_, AppState>, id: String, creds: Option<Credentials>) -> Result<FirmwareCheck, String> {
    state.engine().check_firmware(&id, creds).await
}

/// Hold a firmware file the user chose — the request body is its bytes —
/// until `firmware_install` takes it. One at a time: a second replaces the
/// first.
#[tauri::command]
fn firmware_stage(state: State<AppState>, request: Request<'_>) -> Result<StagedFile, String> {
    let InvokeBody::Raw(data) = request.body() else { return Err("the file has to come as the request's raw body".into()) };
    if data.is_empty() {
        return Err("that file is empty".into());
    }
    if data.len() > MAX_FIRMWARE {
        return Err(format!("that file is {} MB; Meerkat sends files up to {} MB", data.len() >> 20, MAX_FIRMWARE >> 20));
    }
    let token = format!("{:x}", SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
    *state.staged.lock().unwrap() = Some(Staged { token: token.clone(), data: Bytes::from(data.clone()) });
    Ok(StagedFile { token, size: data.len() })
}

/// Send the held file to one camera and wait for it to come back. Progress
/// arrives as `meerkat://install` events; the camera, once it answers, as a
/// `meerkat://event` like any other. `name` is the file's, for messages.
#[tauri::command]
async fn firmware_install<R: Runtime>(app: AppHandle<R>, state: State<'_, AppState>, id: String, token: String, name: String, creds: Option<Credentials>) -> Result<InstallReport, String> {
    let file = {
        let mut held = state.staged.lock().unwrap();
        match held.take() {
            Some(f) if f.token == token => FirmwareFile { name, data: f.data },
            other => {
                *held = other;
                return Err("that file is no longer held; choose it again".into());
            }
        }
    };
    let (a, who) = (app.clone(), id.clone());
    state
        .engine()
        .install_firmware(
            &id,
            file,
            creds,
            move |stage| {
                let _ = a.emit(INSTALL, InstallEvent { id: who.clone(), stage });
            },
            move |e: Event| {
                if matches!(e, Event::Camera { .. }) {
                    let _ = app.emit(EVENT, &e);
                }
            },
        )
        .await
}

/// Open a camera's own web interface in the system browser. Returns the URL
/// opened (in demo mode, the simulator's page on loopback).
///
/// `path` opens a page inside it instead, and must be one the catalogue
/// names (a maker's firmware page), so the webview cannot point the browser
/// anywhere else.
#[tauri::command]
fn open_web_ui<R: Runtime>(app: AppHandle<R>, state: State<AppState>, id: String, path: Option<String>) -> Result<String, String> {
    let engine = state.engine();
    let cam = engine.camera(&id).ok_or("that camera is no longer in the list")?;
    let url = web_page(&engine, &cam, path.as_deref())?;
    app.opener().open_url(&url, None::<&str>).map_err(|e| format!("could not open a browser: {e}"))?;
    Ok(url)
}

fn web_page(engine: &Engine, cam: &Camera, path: Option<&str>) -> Result<String, String> {
    let base = cam.web_url.as_deref().ok_or("this camera has no web UI address")?;
    let url = match path {
        None => base.to_string(),
        Some(p) => {
            if !engine.catalog().firmware.iter().any(|r| r.web_path == Some(p)) {
                return Err(format!("{p} is not a page Meerkat knows"));
            }
            tauri::Url::parse(base).and_then(|u| u.join(p)).map_err(|e| format!("bad web UI address {base}: {e}"))?.to_string()
        }
    };
    Ok(engine.browser_url(&url))
}

/// The temporary addresses Meerkat has added (see `meerkat_core::alias`).
#[tauri::command]
fn aliases(state: State<AppState>) -> Vec<Alias> {
    state.engine().aliases()
}

/// The temporary address that would put this computer on a camera's subnet.
#[tauri::command]
fn plan_alias(state: State<AppState>, id: String) -> Result<Alias, String> {
    state.engine().plan_alias(&id)
}

/// Add one. The system asks for an admin password; the cameras come back with
/// their reach worked out again.
#[tauri::command]
async fn add_alias(state: State<'_, AppState>, alias: Alias) -> Result<Vec<Camera>, String> {
    state.engine().add_alias(alias).await
}

/// Remove the ones listed, or every one.
#[tauri::command]
async fn remove_aliases(state: State<'_, AppState>, only: Option<Vec<Alias>>) -> Result<Vec<Camera>, String> {
    state.engine().remove_aliases(only.as_deref()).await
}

/// A sweep of a /22 holds a socket per probe in flight per driver; macOS
/// starts every app at 256 descriptors.
#[cfg(unix)]
fn raise_fd_limit() {
    unsafe {
        let mut r = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut r) == 0 {
            let want = r.rlim_max.min(8192);
            if r.rlim_cur < want {
                r.rlim_cur = want;
                let _ = libc::setrlimit(libc::RLIMIT_NOFILE, &r);
            }
        }
    }
}

#[cfg(not(unix))]
fn raise_fd_limit() {}

pub fn run() {
    raise_fd_limit();
    let demo = std::env::var("MEERKAT_DEMO").is_ok_and(|v| !v.is_empty() && v != "0") || std::env::args().any(|a| a == "--demo");
    let (engine, sim) = if demo {
        match tauri::async_runtime::block_on(meerkat_sim::Sim::start(meerkat_sim::demo_cameras())) {
            Ok(sim) => (Engine::sandboxed(meerkat_drivers::all(), meerkat_drivers::catalog(), sim.sandbox()), Some(sim)),
            Err(e) => {
                eprintln!("meerkat: could not start the simulator ({e}); using the network");
                (Engine::new(meerkat_drivers::all(), meerkat_drivers::catalog()), None)
            }
        }
    } else {
        (Engine::new(meerkat_drivers::all(), meerkat_drivers::catalog()), None)
    };
    // The demo's cameras are on loopback, which needs no permission.
    let demo = sim.is_some();
    let builder = tauri::Builder::default().setup(move |_| {
        if !demo {
            permissions::check_at_launch(&[permissions::Request::new(
                permissions::Permission::LocalNetwork,
                "Without it, Meerkat cannot find or set up any camera.",
            )]);
        }
        Ok(())
    });
    app(builder, AppState { engine: Mutex::new(Arc::new(engine)), sim: Mutex::new(sim), staged: Mutex::new(None) })
        .build(tauri::generate_context!())
        .expect("error while starting Meerkat")
        .run(|app, event| {
            // Temporary addresses go when Meerkat does (the system asks for
            // the password once more). A restart would drop them anyway.
            if let RunEvent::Exit = event {
                let engine = app.state::<AppState>().engine();
                if !engine.aliases().is_empty() {
                    if let Err(e) = tauri::async_runtime::block_on(engine.remove_aliases(None)) {
                        eprintln!("meerkat: could not remove the temporary addresses ({e}); a restart removes them");
                    }
                }
            }
        });
}

/// Everything but the runtime and the context, so the tests can drive the
/// same commands on Tauri's mock runtime.
fn app<R: Runtime>(builder: Builder<R>, state: AppState) -> Builder<R> {
    builder.plugin(tauri_plugin_opener::init()).manage(state).invoke_handler(tauri::generate_handler![
        app_info,
        set_demo,
        interfaces,
        drivers,
        catalog,
        cameras,
        scan,
        stop_scan,
        forget,
        clear,
        read_network,
        write_network,
        verify,
        firmware_check,
        firmware_stage,
        firmware_install,
        open_web_ui,
        aliases,
        plan_alias,
        add_alias,
        remove_aliases
    ])
}

/// The command layer the webview talks to, driven the way `src/lib/ipc.ts`
/// calls it (same command names, same camelCase argument names), against the
/// simulator. What this cannot cover is the webview itself.
#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::{json, Value};
    use tauri::ipc::{CallbackFn, InvokeBody};
    use tauri::test::{get_ipc_response, mock_builder, mock_context, noop_assets, MockRuntime, INVOKE_KEY};
    use tauri::webview::InvokeRequest;
    use tauri::{Listener, WebviewWindow, WebviewWindowBuilder};

    use super::*;

    fn call(w: &WebviewWindow<MockRuntime>, cmd: &str, args: Value) -> Result<Value, Value> {
        invoke(w, cmd, InvokeBody::Json(args))
    }

    fn invoke(w: &WebviewWindow<MockRuntime>, cmd: &str, body: InvokeBody) -> Result<Value, Value> {
        get_ipc_response(
            w,
            InvokeRequest {
                cmd: cmd.into(),
                callback: CallbackFn(0),
                error: CallbackFn(1),
                url: "tauri://localhost".parse().unwrap(),
                body,
                headers: Default::default(),
                invoke_key: INVOKE_KEY.to_string(),
            },
        )
        .map(|b| b.deserialize::<Value>().unwrap())
    }

    #[test]
    fn the_ui_commands_scan_readdress_and_verify_in_demo_mode() {
        let sim = tauri::async_runtime::block_on(meerkat_sim::Sim::start(meerkat_sim::demo_cameras())).expect("simulator");
        let engine = Engine::sandboxed(meerkat_drivers::all(), meerkat_drivers::catalog(), sim.sandbox());
        let state = AppState { engine: Mutex::new(Arc::new(engine)), sim: Mutex::new(Some(sim)), staged: Mutex::new(None) };
        let app = app(mock_builder(), state).build(mock_context(noop_assets())).expect("app");
        let w = WebviewWindowBuilder::new(&app, "main", Default::default()).build().expect("window");

        let events = Arc::new(Mutex::new(Vec::<Value>::new()));
        let seen = events.clone();
        app.listen(EVENT, move |e| seen.lock().unwrap().push(serde_json::from_str(e.payload()).unwrap()));

        let info = call(&w, "app_info", json!({})).unwrap();
        assert_eq!(info["demo"], true, "{info}");
        assert!(call(&w, "drivers", json!({})).unwrap().as_array().unwrap().len() >= 6);

        // The catalogue comes whole, rows without their match patterns.
        let catalog = call(&w, "catalog", json!({})).unwrap();
        let logins = catalog["logins"].as_array().unwrap();
        assert!(logins.len() > 20 && catalog["firmware"].as_array().unwrap().len() > 20, "{catalog}");
        let bd = logins.iter().find(|r| r["id"] == "birddog-p").unwrap();
        assert_eq!(bd["login"], json!({ "kind": "factory", "username": "", "password": "birddog" }));
        assert!(bd.get("models").is_none() && bd.get("vendors").is_none(), "{bd}");
        let ifaces = call(&w, "interfaces", json!({})).unwrap();
        assert_eq!(ifaces[0]["name"], "sim0", "{ifaces}");

        // The scan returns its summary; cameras stream as events meanwhile.
        let summary = call(&w, "scan", json!({ "req": { "listenMs": 700, "probeTimeoutMs": 400 } })).expect("scan");
        let cams = call(&w, "cameras", json!({})).unwrap();
        let cams = cams.as_array().unwrap();
        assert_eq!(cams.len(), 8, "{summary}\n{cams:#?}");
        let streamed = events.lock().unwrap().iter().filter(|e| e["type"] == "camera").count();
        assert!(streamed >= 8, "{streamed} camera events");

        // Each camera names its catalogue rows: a match for a known model, a
        // hint from its brand when the model is unknown.
        let ue150 = cams.iter().find(|c| c["mac"] == "00:80:45:1a:2b:01").expect("UE150");
        assert_eq!(ue150["catalog"]["firmware"], json!({ "ids": ["panasonic-ue150"], "exact": true }));
        let sony = cams.iter().find(|c| c["vendor"] == "Sony").expect("Sony");
        assert_eq!(sony["catalog"]["logins"]["exact"], false, "{sony}");

        // Only a page the catalogue names opens inside a camera's web UI.
        let engine = app.state::<AppState>().engine();
        let canon = Camera { web_url: Some("http://192.168.10.30/".into()), ..Camera::new("onvif", "Canon", "192.168.10.30".parse().unwrap()) };
        assert_eq!(web_page(&engine, &canon, Some("/admin/system/firmup")).unwrap().split_once("/admin").unwrap().1, "/system/firmup");
        assert!(web_page(&engine, &canon, Some("//example.com/x")).is_err());
        let e = call(&w, "open_web_ui", json!({ "id": ue150["id"], "path": "/elsewhere" })).unwrap_err();
        assert!(e.as_str().is_some_and(|s| s.contains("not a page")), "{e}");

        // Move the wrong-subnet Panasonic onto sim0's subnet, as the Apply button does.
        let p = cams.iter().find(|c| c["mac"] == "00:80:45:1a:2b:01").expect("UE150");
        let id = p["id"].clone();
        let cfg = json!({ "dhcp": false, "ip": "192.168.10.21", "prefix": 24, "gateway": "192.168.10.1", "dns": [] });
        let outcome = call(&w, "write_network", json!({ "id": id, "cfg": cfg, "creds": null })).expect("write");
        assert_eq!(outcome["expectIp"], "192.168.10.21", "{outcome}");
        let back = call(&w, "verify", json!({ "id": id, "outcome": outcome, "timeoutSecs": 5 })).expect("verify");
        assert_eq!((&back["id"], &back["ip"]), (&id, &json!("192.168.10.21")), "{back}");
        assert_eq!(back["reach"]["kind"], "local", "{back}");

        // A refusal comes back as the error string the UI shows.
        let locked = cams.iter().find(|c| c["mac"] == "00:80:45:1a:2b:02").expect("UE100");
        let cfg = json!({ "dhcp": false, "ip": "192.168.10.22", "prefix": 24, "gateway": "192.168.10.1" });
        let e = call(&w, "write_network", json!({ "id": locked["id"], "cfg": cfg, "creds": null })).unwrap_err();
        assert!(e.as_str().is_some_and(|s| s.contains("20 minutes")), "{e}");

        // The BirdDog on its fallback address: plan, add and remove a
        // temporary address the way the detail panel does.
        let q = cams.iter().find(|c| c["ip"] == "192.168.100.100").expect("P400");
        assert_eq!(q["reach"]["kind"], "mismatch");
        let alias = call(&w, "plan_alias", json!({ "id": q["id"] })).expect("plan");
        assert_eq!((&alias["iface"], &alias["ip"], &alias["prefix"]), (&json!("sim0"), &json!("192.168.100.253"), &json!(24)), "{alias}");
        let now = call(&w, "add_alias", json!({ "alias": alias })).expect("add");
        let q2 = now.as_array().unwrap().iter().find(|c| c["id"] == q["id"]).unwrap();
        assert_eq!(q2["reach"]["kind"], "local", "{q2}");
        assert_eq!(call(&w, "aliases", json!({})).unwrap().as_array().unwrap().len(), 1);
        let e = call(&w, "set_demo", json!({ "on": true })).unwrap();
        assert_eq!(e["demo"], true, "already in demo mode: nothing to switch");
        let now = call(&w, "remove_aliases", json!({ "only": [alias] })).expect("remove");
        assert_eq!(now.as_array().unwrap().iter().find(|c| c["id"] == q["id"]).unwrap()["reach"]["kind"], "mismatch");
        assert_eq!(call(&w, "aliases", json!({})).unwrap(), json!([]));

        // Firmware, the way the install dialog sends it: check, stage the
        // bytes, install with the token, progress as events.
        let stages = Arc::new(Mutex::new(Vec::<Value>::new()));
        let st = stages.clone();
        app.listen(INSTALL, move |e| st.lock().unwrap().push(serde_json::from_str(e.payload()).unwrap()));
        let aver = cams.iter().find(|c| c["driver"] == "onvif").expect("ONVIF camera");
        assert_eq!(aver["firmwareVia"], "onvif", "{aver}");
        assert_eq!(cams.iter().filter(|c| !c["firmwareVia"].is_null()).count(), 1);
        let login = json!({ "username": "admin", "password": "admin" });
        let check = call(&w, "firmware_check", json!({ "id": aver["id"], "creds": login })).expect("check");
        assert_eq!((&check["accepts"], &check["version"], &check["driver"]), (&json!(true), &json!("1.00"), &json!("onvif")), "{check}");
        let e = invoke(&w, "firmware_stage", InvokeBody::Json(json!({}))).unwrap_err();
        assert!(e.as_str().is_some_and(|s| s.contains("raw body")), "{e}");
        let image = meerkat_sim::firmware_file("PTZ330UV", "1.10");
        let held = invoke(&w, "firmware_stage", InvokeBody::Raw(image.clone())).expect("stage");
        assert_eq!(held["size"], image.len(), "{held}");
        let e = call(&w, "firmware_install", json!({ "id": aver["id"], "token": "nope", "name": "fw.bin", "creds": login })).unwrap_err();
        assert!(e.as_str().is_some_and(|s| s.contains("no longer held")), "{e}");
        let report = call(&w, "firmware_install", json!({ "id": aver["id"], "token": held["token"], "name": "fw.bin", "creds": login })).expect("install");
        assert_eq!((&report["before"], &report["after"], &report["back"]), (&json!("1.00"), &json!("1.10"), &json!(true)), "{report}");
        let kinds: Vec<Value> = stages.lock().unwrap().iter().map(|e| e["stage"]["kind"].clone()).collect();
        assert_eq!(kinds, ["preparing", "pausing", "sending", "installing", "looking"].map(Value::from), "{:?}", stages.lock().unwrap());
        assert!(stages.lock().unwrap().iter().all(|e| e["id"] == aver["id"]));
        // The file is taken by the install: it cannot be sent twice.
        let e = call(&w, "firmware_install", json!({ "id": aver["id"], "token": held["token"], "name": "fw.bin", "creds": login })).unwrap_err();
        assert!(e.as_str().is_some_and(|s| s.contains("no longer held")), "{e}");

        // The table can be cleared once the scan is over.
        call(&w, "clear", json!({})).unwrap();
        assert_eq!(call(&w, "cameras", json!({})).unwrap(), json!([]));
    }
}
