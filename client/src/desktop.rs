use crate::{
    connection::{Config, Connection},
    preview::Preview,
    results::Results,
};
use serde_json::{Value, json};
use std::sync::Mutex;
use tauri::{AppHandle, Manager, RunEvent, State, async_runtime::spawn_blocking, ipc::Response};

const OFFLINE: &str = "먼저 장치에 연결하세요.";

// Control can block while a publisher starts. Never hold the viewer or
// history locks while waiting for a reply.
#[derive(Default)]
struct Client {
    link: Mutex<Option<Connection>>,
    viewer: Mutex<Option<Preview>>,
    results: Mutex<Option<Results>>,
}

impl Client {
    fn close(&self) {
        let mut slot = self.link.lock().unwrap();
        slot.take();
        self.viewer.lock().unwrap().take();
        self.results.lock().unwrap().take();
    }

    fn with_link<T>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut slot = self.link.lock().unwrap();
        let result = f(slot.as_mut().ok_or(OFFLINE)?);
        if result.is_err() {
            slot.take();
            self.viewer.lock().unwrap().take();
        }
        result
    }
}

// JSON numbers in the webview cannot represent every u64. Keep version
// tokens opaque to the editor, including on the request back to the server.
fn list_tokens(mut reply: Value) -> Value {
    if reply.get("audits").is_some()
        && (!reply["list_version"].is_u64() || !reply["audits"].is_array())
    {
        return json!({"ok":false,"error":"invalid_result"});
    }
    if let Some(items) = reply.get_mut("audits").and_then(Value::as_array_mut) {
        if items.len() > 32
            || !items
                .iter()
                .all(|item| item["audit_id"].is_string() && item["revision"].is_u64())
        {
            return json!({"ok":false,"error":"invalid_result"});
        }
        for item in items {
            item["revision"] = json!(item["revision"].to_string());
        }
        reply["list_version"] = json!(reply["list_version"].to_string());
    }
    reply
}

#[test]
fn versions_keep_all_digits_in_webview() {
    let reply = list_tokens(json!({
        "ok":true, "list_version":u64::MAX,
        "audits":[{"audit_id":"check","revision":u64::MAX-1}]
    }));
    assert_eq!(reply["list_version"], u64::MAX.to_string());
    assert_eq!(reply["audits"][0]["revision"], (u64::MAX - 1).to_string());
    let pause = json!({"ok":true, "paused":true});
    assert_eq!(list_tokens(pause.clone()), pause);
    assert_eq!(
        list_tokens(json!({"ok":true,"list_version":1,"audits":[false]}))["ok"],
        false
    );
}

#[tauri::command]
async fn connect(app: AppHandle, config: Config) -> Result<Value, String> {
    spawn_blocking(move || {
        let client = app.state::<Client>();
        let mut slot = client.link.lock().unwrap();
        if slot.is_some() {
            return Err("기존 연결을 먼저 해제하세요.".into());
        }
        let mut link = Connection::connect(config)?;
        // audit_disabled is a valid reply. Streaming can still be used.
        let reply = link.request(json!({"op":"audit_list"}))?;
        let info = json!({"rtsp_port": link.rtsp_port, "audit": list_tokens(reply)});
        *slot = Some(link);
        Ok(info)
    })
    .await
    .map_err(|_| "연결 작업이 중단되었습니다.")?
}

#[tauri::command(async)]
fn disconnect(client: State<Client>) {
    client.close();
}

#[tauri::command(async)]
fn check(client: State<Client>) -> Result<(), String> {
    client.with_link(Connection::check)
}

#[tauri::command]
async fn control(app: AppHandle, mut request: Value) -> Result<Value, String> {
    match request["op"].as_str() {
        Some(
            "audit_list" | "audit_add" | "audit_update" | "audit_delete" | "audit_reorder"
            | "audit_pause" | "audit_resume" | "audit_queue_clear" | "start" | "update" | "stop",
        ) => {}
        _ => return Ok(json!({"ok":false, "error":"invalid_command"})),
    }
    for key in ["revision", "list_version"] {
        if let Some(value) = request[key].as_str() {
            let Ok(n) = value.parse::<u64>() else {
                return Ok(json!({"ok":false, "error":"invalid_request"}));
            };
            request[key] = json!(n);
        }
    }
    spawn_blocking(move || {
        app.state::<Client>()
            .with_link(|link| link.request(request))
            .map(list_tokens)
    })
    .await
    .map_err(|_| "제어 작업이 중단되었습니다.")?
}

#[tauri::command(async)]
fn preview(client: State<Client>, source: Option<String>) -> Result<(), String> {
    if let Some(source) = source {
        let slot = client.link.lock().unwrap();
        let viewer = Preview::start(slot.as_ref().ok_or(OFFLINE)?.rtsp_port, source)?;
        *client.viewer.lock().unwrap() = Some(viewer);
    } else {
        client.viewer.lock().unwrap().take();
    }
    Ok(())
}

#[tauri::command]
fn frame(client: State<Client>) -> Result<Response, String> {
    let mut viewer = client.viewer.lock().unwrap();
    let frame = viewer.as_ref().ok_or(OFFLINE)?.frame();
    if frame.is_err() {
        viewer.take();
    }
    frame.map(Response::new)
}

#[tauri::command]
fn receive(client: State<Client>, host: String, port: u16) -> Result<(), String> {
    let results = Results::start(host, port)?;
    *client.results.lock().unwrap() = Some(results);
    Ok(())
}

#[tauri::command]
fn history(client: State<Client>) -> Option<Value> {
    client.results.lock().unwrap().as_ref().map(Results::list)
}

#[tauri::command(async)]
fn detail(client: State<Client>, id: u64) -> Result<Value, String> {
    let results = client.results.lock().unwrap().clone().ok_or(OFFLINE)?;
    results.detail(id)
}

#[tauri::command(async)]
fn photo(client: State<Client>, id: u64) -> Result<Response, String> {
    let results = client.results.lock().unwrap().clone().ok_or(OFFLINE)?;
    results.photo(id).map(Response::new)
}

pub fn run() {
    tauri::Builder::default()
        .manage(Client::default())
        .on_page_load(|window, payload| {
            if let tauri::webview::PageLoadEvent::Started = payload.event() {
                window.state::<Client>().close();
            }
        })
        .invoke_handler(tauri::generate_handler![
            connect, disconnect, check, control, preview, frame, receive, history, detail, photo
        ])
        .build(tauri::generate_context!())
        .expect("Vision Gate 초기화 실패")
        .run(|app, event| {
            // Tauri can terminate the process without dropping managed state.
            if let RunEvent::Exit = event {
                app.state::<Client>().close();
            }
        });
}
