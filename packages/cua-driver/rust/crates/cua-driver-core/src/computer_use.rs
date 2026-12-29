use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use serde_json::{json, Value};

use crate::protocol::{Content, ToolResult};
use crate::tool::{DispatchSessionIdentity, Tool, ToolDef, ToolRegistry};

mod action;
mod wait;

const MAX_MODEL_IMAGE_BYTES: usize = 4 * 1024 * 1024;
/// Re-encode large PNG screenshots (> 350 KB raw, ~467 KB base64) to JPEG
/// quality 82 so MCP JSON responses stay well below 1 MiB host limits without
/// sacrificing native pixel coordinates or UI text legibility.
const PNG_JPEG_COMPRESSION_THRESHOLD_BYTES: usize = 350 * 1024;
/// Default inline AX text budget in UTF-8 bytes (~40 KB), keeping inline tool
/// output safely under 48 KB host truncation thresholds even for CJK-heavy UIs
/// while spilling the complete snapshot to a session-private file on overflow.
const DEFAULT_INLINE_TEXT_BYTES: usize = 40 * 1024;
const MAX_SPILL_FILES_PER_SESSION: usize = 8;

#[derive(Clone, Copy)]
enum TextBudget {
    Bytes(usize),
    Chars(usize),
    Unlimited,
}

impl TextBudget {
    fn measure(self, line: &str) -> usize {
        match self {
            Self::Bytes(_) => line.len() + 1,
            Self::Chars(_) => line.chars().count() + 1,
            Self::Unlimited => 0,
        }
    }

    fn limit(self) -> usize {
        match self {
            Self::Bytes(n) | Self::Chars(n) => n,
            Self::Unlimited => usize::MAX,
        }
    }
}

struct SpillRing {
    dir: PathBuf,
    next_seq: u64,
    files: VecDeque<PathBuf>,
}

impl SpillRing {
    fn new(session_id: &str) -> std::io::Result<Self> {
        let mut hash: u64 = 0xcbf29ce484222325;
        for b in session_id.as_bytes() {
            hash ^= *b as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
        let dir = std::env::temp_dir().join(format!(
            "cua-ax-{}-{hash:016x}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        Ok(Self {
            dir,
            next_seq: 0,
            files: VecDeque::new(),
        })
    }

    fn write(&mut self, content: &str) -> std::io::Result<PathBuf> {
        self.next_seq += 1;
        let path = self.dir.join(format!("ax-{:04}.txt", self.next_seq));
        std::fs::write(&path, content)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        self.files.push_back(path.clone());
        while self.files.len() > MAX_SPILL_FILES_PER_SESSION {
            if let Some(old) = self.files.pop_front() {
                let _ = std::fs::remove_file(old);
            }
        }
        Ok(path)
    }
}

impl Drop for SpillRing {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn compress_large_png_images(result: &mut ToolResult) -> Result<(), ToolResult> {
    for part in &mut result.content {
        if let Content::Image {
            data, mime_type, ..
        } = part
        {
            if mime_type == "image/png"
                && data.len() >= PNG_JPEG_COMPRESSION_THRESHOLD_BYTES.div_ceil(3) * 4
            {
                let png = match BASE64.decode(data.as_bytes()) {
                    Ok(bytes) => bytes,
                    Err(e) => {
                        return Err(error("screenshot_unavailable", e.to_string(), false));
                    }
                };
                if png.len() <= PNG_JPEG_COMPRESSION_THRESHOLD_BYTES {
                    continue;
                }
                match crate::image_utils::png_bytes_to_jpeg(&png, 82) {
                    Ok(jpeg) => {
                        if jpeg.len() > MAX_MODEL_IMAGE_BYTES {
                            return Err(error(
                                "screenshot_unavailable",
                                "Image exceeds the model image budget.",
                                false,
                            ));
                        }
                        if jpeg.len() < png.len() || png.len() > MAX_MODEL_IMAGE_BYTES {
                            *data = BASE64.encode(jpeg);
                            *mime_type = "image/jpeg".into();
                            if let Some(metadata) = &mut result.structured_content {
                                metadata["screenshot_mime_type"] = json!("image/jpeg");
                            }
                        }
                    }
                    Err(e) => {
                        if png.len() > MAX_MODEL_IMAGE_BYTES {
                            return Err(error("screenshot_unavailable", e.to_string(), false));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

pub(crate) struct Entry(ToolDef);

impl Entry {
    pub(crate) fn new(spec: cua_driver_contract::computer_use::ComputerUseTool) -> Self {
        Self(ToolDef {
            name: spec.name.into(),
            description: spec.description.into(),
            input_schema: spec.input_schema,
            read_only: spec.read_only,
            destructive: false,
            idempotent: spec.read_only,
            open_world: !spec.read_only,
        })
    }
}

#[async_trait::async_trait]
impl Tool for Entry {
    fn def(&self) -> &ToolDef {
        &self.0
    }
    async fn invoke(&self, _args: Value) -> ToolResult {
        error(
            "unsupported_on_platform",
            "This app operation has no native implementation on this platform.",
            false,
        )
    }
}

#[derive(Default)]
pub(crate) struct ComputerUseRuntime {
    waits: wait::Cancellations,
    apps: Mutex<HashMap<(DispatchSessionIdentity, String), Arc<tokio::sync::Mutex<AppState>>>>,
    desktops:
        Mutex<HashMap<DispatchSessionIdentity, Arc<tokio::sync::Mutex<Option<DesktopFrame>>>>>,
    spills: Mutex<HashMap<String, SpillRing>>,
}

#[derive(Clone, Copy)]
struct DesktopFrame {
    image: [f64; 2],
    screen: [f64; 2],
    scale: f64,
}

impl DesktopFrame {
    fn from_capture(value: &Value) -> Option<Self> {
        let frame = Self {
            image: [
                value["screenshot_width"].as_f64()?,
                value["screenshot_height"].as_f64()?,
            ],
            screen: [
                value["screen_width"].as_f64()?,
                value["screen_height"].as_f64()?,
            ],
            scale: value["scale_factor"].as_f64().unwrap_or(1.0),
        };
        let valid = frame
            .image
            .iter()
            .chain(frame.screen.iter())
            .chain([&frame.scale])
            .all(|n| n.is_finite() && *n > 0.0);
        valid.then_some(frame)
    }
    fn map(&self, input: &mut Value, x: &str, y: &str) -> Result<(), ToolResult> {
        for (axis, key) in [x, y].into_iter().enumerate() {
            let value = input[key]
                .as_f64()
                .filter(|n| n.is_finite() && *n >= 0.0 && *n < self.image[axis])
                .ok_or_else(|| {
                    error(
                        "invalid_arguments",
                        format!("{key} must be inside the current desktop screenshot."),
                        false,
                    )
                })?;
            input[key] = json!(value * self.screen[axis] / self.image[axis]);
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct ShotFrame {
    width: f64,
    height: f64,
    scale: f64,
}

fn window_size(window: &Value) -> Option<(f64, f64)> {
    let bounds = window.get("bounds").unwrap_or(window);
    let width = bounds.get("width").or_else(|| bounds.get("w"))?.as_f64()?;
    let height = bounds.get("height").or_else(|| bounds.get("h"))?.as_f64()?;
    (width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0)
        .then_some((width, height))
}

impl ShotFrame {
    fn from_capture(capture: &Value, window: &Value) -> Option<Self> {
        let (width, height) = window_size(capture.get("window_bounds").unwrap_or(window))?;
        let scale = capture["screenshot_scale"].as_f64()?;
        (scale.is_finite() && scale > 0.0).then_some(Self {
            width,
            height,
            scale,
        })
    }

    fn matches(&self, window: &Value) -> bool {
        window_size(window) == Some((self.width, self.height))
    }

    fn native_frame(&self) -> Value {
        json!({"width":self.width,"height":self.height,"scale":self.scale})
    }
}

#[derive(Clone, Default)]
struct AppState {
    window: Option<(u64, u64)>,
    delivered_revision: Option<String>,
    lineage: Option<String>,
    ids: HashMap<u64, u64>,
    next_id: u64,
    tokens: HashMap<u64, String>,
    shot: Option<ShotFrame>,
    shot_failure: Option<&'static str>,
    bound_once: bool,
    last_action: Option<std::time::Instant>,
}

pub(crate) fn error(code: &str, reason: impl Into<String>, sent: bool) -> ToolResult {
    ToolResult::computer_use_error(code, reason, sent)
}

fn text(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|part| match part {
            Content::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn checked(result: ToolResult, mutating: bool) -> Result<ToolResult, ToolResult> {
    if result.is_error != Some(true) {
        return Ok(result);
    }
    let structured = result.structured_content.as_ref();
    let message = text(&result);
    let code = structured
        .and_then(|value| value.get("code").or_else(|| value.pointer("/refusal/code")))
        .and_then(Value::as_str)
        .or_else(|| {
            [
                "no_focused_text_input",
                "not_settable",
                "write_not_applied",
                "user_input_detected",
                "foreground_unavailable",
                "target_occluded",
                "text_delivery_stalled",
            ]
            .into_iter()
            .find(|code| message.contains(&format!("{code}:")))
        })
        .unwrap_or("operation_failed");
    let stale = matches!(
        code,
        "stale_element_token"
            | "invalid_element_token"
            | "generation_mismatch"
            | "snapshot_id_required"
    );
    let pre_dispatch = stale
        || structured.is_some_and(|value| value["effect"] == "refused")
        || matches!(
            code,
            "no_focused_text_input" | "not_settable" | "foreground_unavailable" | "target_occluded"
        );
    let sent = structured
        .and_then(|value| value.get("sent"))
        .and_then(Value::as_bool)
        .unwrap_or(mutating && !pre_dispatch);
    Err(error(
        if stale { "element_stale" } else { code },
        message,
        sent,
    ))
}

fn authorize_app(
    name: &str,
    args: &Value,
    pid: Option<u64>,
    window: Option<u64>,
) -> Result<(), ToolResult> {
    let mut resolved = args.clone();
    if let Some(pid) = pid {
        resolved["pid"] = json!(pid);
    }
    if let Some(window) = window {
        resolved["window_id"] = json!(window);
    }
    crate::policy::authorize_tool_call(name, &resolved)
        .map_err(|reason| error("permission_denied", reason.to_string(), false))
}

fn validate(name: &str, args: &Value) -> Result<(), ToolResult> {
    let spec = cua_driver_contract::computer_use::tools()
        .into_iter()
        .find(|tool| tool.name == name)
        .ok_or_else(|| error("unsupported_on_platform", "Unknown app operation.", false))?;
    let Some(input) = args.as_object() else {
        return Err(error(
            "invalid_arguments",
            "Arguments must be an object.",
            false,
        ));
    };
    let properties = spec.input_schema["properties"].as_object().unwrap();
    let desktop = input.get("scope").is_some_and(|scope| scope == "desktop");
    if name != "get_state"
        && (desktop == input.contains_key("app")
            || matches!(name, "key_down" | "key_up") && !desktop)
    {
        return Err(error(
            "invalid_arguments",
            "Select exactly one app or scope:desktop. key_down/key_up require desktop scope.",
            false,
        ));
    }
    if desktop && input.contains_key("element") {
        return Err(error(
            "invalid_arguments",
            "Desktop input requires screenshot coordinates, not an app element ID.",
            false,
        ));
    }
    for field in spec.input_schema["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        if !input.contains_key(field) {
            return Err(error(
                "invalid_arguments",
                format!("{field} is required."),
                false,
            ));
        }
    }
    for (field, value) in input {
        let schema = properties.get(field).ok_or_else(|| {
            error(
                "invalid_arguments",
                format!("Unknown app option {field}."),
                false,
            )
        })?;
        let typed = match schema["type"].as_str() {
            Some("string") => value.is_string(),
            Some("integer") => value.is_i64() || value.is_u64(),
            Some("number") => value.is_number(),
            Some("boolean") => value.is_boolean(),
            Some("object") => value.is_object(),
            Some("array") => {
                // The JS click API also accepts one modifier as a string.
                name == "click" && field == "key" && value.is_string()
                    || value
                        .as_array()
                        .is_some_and(|values| values.iter().all(Value::is_string))
            }
            _ if field == "condition" => value.is_object(),
            _ => {
                value.is_string()
                    || value
                        .as_array()
                        .is_some_and(|values| values.iter().all(Value::is_string))
            }
        };
        let range = value.as_f64().is_none_or(|number| {
            schema["minimum"]
                .as_f64()
                .is_none_or(|minimum| number >= minimum)
                && schema["maximum"]
                    .as_f64()
                    .is_none_or(|maximum| number <= maximum)
        });
        let enumeration = schema["enum"]
            .as_array()
            .is_none_or(|choices| choices.contains(value));
        let length = value.as_str().is_none_or(|text| {
            schema["minLength"]
                .as_u64()
                .is_none_or(|min| text.chars().count() >= min as usize)
        }) && value.as_array().is_none_or(|values| {
            schema["minItems"]
                .as_u64()
                .is_none_or(|min| values.len() >= min as usize)
        });
        if !typed || !range || !enumeration || !length {
            return Err(error(
                "invalid_arguments",
                format!("Invalid value for {field}."),
                false,
            ));
        }
    }
    if let Some(wait) = input.get("wait_for") {
        if desktop {
            return Err(error(
                "invalid_arguments",
                "wait_for requires an app target.",
                false,
            ));
        }
        wait::Request::parse(wait.clone())?;
    }
    if name == "wait_for" {
        let mut request = json!({"condition":input["condition"]});
        if let Some(timeout) = input.get("timeout_ms") {
            request["timeout_ms"] = timeout.clone();
        }
        wait::Request::parse(request)?;
    }
    if input.contains_key("element") && (input.contains_key("x") || input.contains_key("y")) {
        return Err(error(
            "invalid_arguments",
            "Use an element ID or coordinates, not both.",
            false,
        ));
    }
    Ok(())
}

fn normalized_path(value: &str) -> Option<String> {
    let windows = value.as_bytes().get(1) == Some(&b':') || value.starts_with("\\\\");
    if !value.starts_with('/') && !windows {
        return None;
    }
    let value = if windows {
        value.replace('\\', "/").to_lowercase()
    } else {
        value.to_owned()
    };
    let mut components = Vec::new();
    for component in value.split('/') {
        match component {
            "." => {}
            ".." if components.last().is_some_and(|last| *last != "") => {
                components.pop();
            }
            ".." => {}
            _ => components.push(component),
        }
    }
    Some(components.join("/").trim_end_matches('/').to_owned())
}

fn identity(app: &Value) -> String {
    let launch = app["launch_path"].as_str().unwrap_or_default();
    let bundle = app["bundle_id"].as_str().unwrap_or_default();
    if opaque_launch(app) {
        return launch.to_owned();
    }
    normalized_path(launch)
        .or_else(|| (!bundle.is_empty()).then(|| bundle.to_owned()))
        .unwrap_or_else(|| app["name"].as_str().unwrap_or_default().to_owned())
}

fn is_linux_daemon_name(lower_name: &str) -> bool {
    matches!(
        lower_name,
        "gnome-shell"
            | "plasmashell"
            | "xfce4-panel"
            | "xfdesktop"
            | "xfwm4"
            | "mutter"
            | "kwin_x11"
            | "kwin_wayland"
            | "ibus-daemon"
            | "ibus-x11"
            | "fcitx"
            | "fcitx5"
            | "xdg-desktop-portal"
            | "at-spi-bus-launcher"
            | "at-spi2-registryd"
            | "gvfsd"
            | "dunst"
            | "polybar"
            | "plank"
            | "tint2"
            | "nm-applet"
            | "blueman-applet"
            | "qwen-cua-driver"
            | "node"
    ) || lower_name.starts_with("gsd-")
        || lower_name.starts_with("xdg-desktop-portal-")
        || lower_name.starts_with("gvfsd-")
}

fn should_keep_state_app(app: &Value, titled_apps: &HashSet<String>, is_macos: bool) -> bool {
    let id = identity(app);
    if titled_apps.contains(&id) {
        return true;
    }
    let running = app["running"] == true;
    let bundle = app["bundle_id"].as_str().unwrap_or("");
    if running && bundle == "com.apple.finder" {
        return true;
    }
    let launch = app["launch_path"].as_str().unwrap_or("");
    let is_sys_lib = launch.starts_with("/System/Library/") || id.starts_with("/System/Library/");
    if is_sys_lib {
        return false;
    }
    let is_sys_app =
        launch.starts_with("/System/Applications/") || id.starts_with("/System/Applications/");
    if !running && is_sys_app {
        return false;
    }
    if running {
        let is_cli = is_macos
            && (launch.starts_with("/usr/")
                || launch.starts_with("/opt/")
                || launch.starts_with("/bin/")
                || launch.starts_with("/sbin/")
                || id.starts_with("/usr/")
                || id.starts_with("/opt/")
                || id.starts_with("/bin/")
                || id.starts_with("/sbin/"));
        let lower_name = app["name"].as_str().unwrap_or("").to_ascii_lowercase();
        let lower_launch = launch.to_ascii_lowercase();
        let win_daemon = matches!(
            lower_name.as_str(),
            "textinputhost"
                | "textinputhost.exe"
                | "shellexperiencehost"
                | "shellexperiencehost.exe"
                | "startmenuexperiencehost"
                | "startmenuexperiencehost.exe"
                | "searchhost"
                | "searchhost.exe"
                | "searchapp"
                | "searchapp.exe"
                | "lockapp"
                | "lockapp.exe"
                | "applicationframehost"
                | "applicationframehost.exe"
                | "systemsettingsbroker"
                | "runtimebroker"
                | "dllhost"
                | "conhost"
                | "ctfmon"
                | "sihost"
                | "dwm"
                | "widgets"
                | "widgetboard"
                | "qwen-cua-driver"
                | "qwen-cua-driver.exe"
                | "node.exe"
        ) || lower_launch.contains("\\windows\\systemapps\\")
            || lower_launch.contains("\\windows\\immersivecontrolpanel\\");
        let linux_daemon = is_linux_daemon_name(&lower_name);
        if is_cli
            || win_daemon
            || linux_daemon
            || app["name"]
                .as_str()
                .is_some_and(|n| matches!(n, "Cua Driver" | "node" | "WPS Office Service"))
        {
            return false;
        }
    }
    true
}

fn build_launch_app_input(app: &Value, selector: &str, is_windows: bool, is_linux: bool) -> Value {
    let launch = app["launch_path"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| app["bundle_id"].as_str().filter(|s| !s.is_empty()))
        .or_else(|| app["name"].as_str().filter(|s| !s.is_empty()))
        .unwrap_or(selector);
    if is_windows {
        json!({"name": app["name"], "launch_path": launch})
    } else if is_linux {
        let name = app["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(selector);
        let mut input = json!({"name": name, "launch_path": launch});
        if let Some(bundle_id) = app["bundle_id"].as_str().filter(|s| !s.is_empty()) {
            input["bundle_id"] = json!(bundle_id);
        }
        input
    } else {
        json!({"name": launch})
    }
}

fn opaque_launch(app: &Value) -> bool {
    let launch = app["launch_path"].as_str().unwrap_or_default();
    let bundle = app["bundle_id"].as_str().unwrap_or_default();
    !bundle.starts_with('/')
        && normalized_path(bundle).is_some()
        && !launch.is_empty()
        && launch != bundle
}

fn resolve_app(apps: &Value, selector: &str) -> Result<Value, ToolResult> {
    if selector.trim().is_empty() {
        return Err(error(
            "app_not_found",
            "An exact application selector is required.",
            false,
        ));
    }
    let path = normalized_path(selector);
    let needle = selector.trim().to_lowercase();
    let matches = apps
        .as_array()
        .into_iter()
        .flatten()
        .filter(|app| {
            identity(app) == selector
                || if let Some(path) = &path {
                    ["launch_path", "bundle_id"]
                        .iter()
                        .filter(|key| **key != "launch_path" || !opaque_launch(app))
                        .any(|key| {
                            app[*key].as_str().and_then(normalized_path).as_ref() == Some(path)
                        })
                } else {
                    ["name", "bundle_id"].iter().any(|key| {
                        app[*key]
                            .as_str()
                            .is_some_and(|value| value.to_lowercase() == needle)
                    })
                }
        })
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [] => Err(error(
            "app_not_found",
            format!("No application matches {selector:?}."),
            false,
        )),
        [app] => Ok((*app).clone()),
        many => {
            // On Windows, an app frequently appears both as a running process and as
            // a non-running Start-Menu shortcut with the same display name, or across
            // multiple PIDs sharing the exact same executable identity. Prefer a
            // unique running instance; if all running (or all matched) entries share
            // the exact same identity, no selector could ever disambiguate them, so
            // pick the active instance or first match rather than dead-ending.
            let running: Vec<&&Value> = many.iter().filter(|a| a["running"] == true).collect();
            if running.len() == 1 {
                Ok((*running[0]).clone())
            } else if running.len() > 1 {
                let first_id = identity(running[0]);
                let same_identity = running
                    .iter()
                    .all(|a| identity(a).eq_ignore_ascii_case(&first_id));
                if same_identity {
                    let chosen = running
                        .iter()
                        .find(|a| a["active"] == true)
                        .copied()
                        .unwrap_or(running[0]);
                    Ok((*chosen).clone())
                } else {
                    Err(error(
                        "app_ambiguous",
                        "Use a unique application identifier or absolute path.",
                        false,
                    ))
                }
            } else {
                let first_id = identity(many[0]);
                let same_identity = many
                    .iter()
                    .all(|a| identity(a).eq_ignore_ascii_case(&first_id));
                if same_identity {
                    Ok((*many[0]).clone())
                } else {
                    Err(error(
                        "app_ambiguous",
                        "Use a unique application identifier or absolute path.",
                        false,
                    ))
                }
            }
        }
    }
}

fn normalize_window_selector(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut prev_space = true;
    for ch in value.chars() {
        if matches!(ch, '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{FEFF}') {
            continue;
        }
        let mapped = match ch {
            '\u{2014}' | '\u{2013}' | '\u{2212}' | '\u{00B7}' => '-',
            c if c.is_whitespace() => ' ',
            c => c,
        };
        if mapped == ' ' {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            for lower in mapped.to_lowercase() {
                out.push(lower);
            }
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn canonical_app_for_pid(apps: &Value, pid: u64) -> Option<Value> {
    let candidates: Vec<&Value> = apps
        .as_array()
        .into_iter()
        .flatten()
        .filter(|app| app["pid"].as_u64() == Some(pid))
        .collect();
    match candidates.as_slice() {
        [] => None,
        [app] => Some((*app).clone()),
        many => {
            let running: Vec<&&Value> = many.iter().filter(|a| a["running"] == true).collect();
            let pool: Vec<&Value> = if running.is_empty() {
                many.to_vec()
            } else {
                running.into_iter().copied().collect()
            };
            if pool.len() == 1 {
                return Some(pool[0].clone());
            }
            let first_id = identity(pool[0]);
            if pool
                .iter()
                .all(|a| identity(a).eq_ignore_ascii_case(&first_id))
            {
                let chosen = pool
                    .iter()
                    .find(|a| a["active"] == true)
                    .copied()
                    .unwrap_or(pool[0]);
                Some(chosen.clone())
            } else {
                None
            }
        }
    }
}

fn resolve_window_by_title(
    apps: &Value,
    windows: &Value,
    selector: &str,
) -> Option<(Value, Option<u64>)> {
    let needle = normalize_window_selector(selector);
    if needle.is_empty() {
        return None;
    }
    let window_list = windows.as_array()?;
    let mut exact_matches: Vec<(&Value, u64, Value)> = Vec::new();
    let mut segment_matches: Vec<(&Value, u64, Value)> = Vec::new();
    for w in window_list {
        let Some(raw_title) = w["title"].as_str().map(str::trim).filter(|t| !t.is_empty()) else {
            continue;
        };
        let Some(pid) = w["pid"].as_u64().filter(|p| *p > 0) else {
            continue;
        };
        let app = canonical_app_for_pid(apps, pid).unwrap_or_else(|| {
            let fallback_name = w["app_name"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(raw_title);
            json!({
                "name": fallback_name,
                "bundle_id": format!("{fallback_name}#pid:{pid}"),
                "pid": pid,
                "running": true,
            })
        });
        let norm_title = normalize_window_selector(raw_title);
        let app_name = app["name"].as_str().unwrap_or_default();
        let app_id = identity(&app);
        let matches_header = (!app_name.is_empty()
            && normalize_window_selector(&format!("{app_name} - {raw_title}")) == needle)
            || (!app_id.is_empty()
                && normalize_window_selector(&format!("{app_id} - {raw_title}")) == needle);
        if norm_title == needle || matches_header {
            exact_matches.push((w, pid, app));
        } else if norm_title.split(" - ").any(|seg| seg.trim() == needle) {
            segment_matches.push((w, pid, app));
        }
    }
    let chosen_matches = if !exact_matches.is_empty() {
        exact_matches
    } else {
        segment_matches
    };
    if chosen_matches.is_empty() {
        return None;
    }
    let matched_pids: HashSet<u64> = chosen_matches.iter().map(|(_, pid, _)| *pid).collect();
    if matched_pids.len() != 1 {
        return None;
    }
    let matched_app = chosen_matches[0].2.clone();
    let mut matched_wids: Vec<u64> = chosen_matches
        .iter()
        .filter_map(|(w, _, _)| w["window_id"].as_u64())
        .collect();
    matched_wids.sort_unstable();
    matched_wids.dedup();
    let preferred_wid = if matched_wids.len() == 1 {
        Some(matched_wids[0])
    } else {
        None
    };
    Some((matched_app, preferred_wid))
}

fn parse_window_qualified_selector(selector: &str) -> Option<(&str, u64)> {
    let (base, wid_str) = selector.rsplit_once("#window:")?;
    if base.trim().is_empty() {
        return None;
    }
    let wid = wid_str.parse::<u64>().ok().filter(|w| *w > 0)?;
    Some((base, wid))
}

fn parse_pid_qualified_selector(selector: &str) -> Option<(&str, u64)> {
    let (name, pid_str) = selector.rsplit_once("#pid:")?;
    if name.trim().is_empty() {
        return None;
    }
    let pid = pid_str.parse::<u64>().ok().filter(|p| *p > 0)?;
    Some((name, pid))
}

impl AppState {
    fn select_window(
        &mut self,
        pid: u64,
        windows: &Value,
        preferred_window_id: Option<u64>,
    ) -> Result<Value, ToolResult> {
        let all_windows: Vec<&Value> = windows.as_array().into_iter().flatten().collect();
        let chosen: Option<&Value> = if let Some(pref_wid) = preferred_window_id {
            all_windows
                .iter()
                .copied()
                .find(|window| window["window_id"].as_u64() == Some(pref_wid))
        } else {
            let selected: Vec<&Value> = all_windows
                .iter()
                .copied()
                .filter(|window| window["is_app_target"] == true)
                .collect();
            match selected.as_slice() {
                [window] => Some(*window),
                [] => self.window.and_then(|(prev_pid, prev_wid)| {
                    (prev_pid == pid)
                        .then(|| {
                            all_windows.iter().copied().find(|window| {
                                window["window_id"].as_u64() == Some(prev_wid)
                                    && window["is_on_screen"] != false
                                    && window["minimized"] != true
                            })
                        })
                        .flatten()
                }),
                _ => None,
            }
        };
        let Some(window) = chosen else {
            self.invalidate();
            return Err(error(
                "window_not_found",
                "The app has no unambiguous selected window.",
                false,
            ));
        };
        let Some(window_id) = window["window_id"].as_u64() else {
            return Err(error(
                "window_not_found",
                "The selected window has no native identity.",
                false,
            ));
        };
        let key = (window["pid"].as_u64().unwrap_or(pid), window_id);
        if self.window != Some(key) {
            self.invalidate();
            self.window = Some(key);
        }
        Ok((*window).clone())
    }

    fn invalidate(&mut self) {
        self.window = None;
        self.delivered_revision = None;
        self.lineage = None;
        self.ids.clear();
        self.tokens.clear();
        self.shot = None;
        self.shot_failure = None;
        self.bound_once = false;
    }

    fn id(&mut self, native: u64) -> u64 {
        *self.ids.entry(native).or_insert_with(|| {
            self.next_id += 1;
            self.next_id
        })
    }

    #[cfg(test)]
    fn render(&mut self, raw: &str, budget: usize) -> (String, bool) {
        let (text, overflow) = self.render_with_budget(raw, TextBudget::Chars(budget));
        (text, overflow.is_some())
    }

    fn render_with_budget(&mut self, raw: &str, budget: TextBudget) -> (String, Option<String>) {
        let mut all_lines = Vec::new();
        for line in raw.lines() {
            let start = line.find('[').filter(|start| {
                line[..*start]
                    .chars()
                    .all(|c| c.is_whitespace() || matches!(c, '+' | '-' | '~'))
            });
            let rendered = if let Some(start) = start {
                let end = line[start..].find(']').map(|end| end + start);
                if let Some((end, native)) =
                    end.and_then(|end| line[start + 1..end].parse::<u64>().ok().map(|id| (end, id)))
                {
                    format!(
                        "{}[{}]{}",
                        &line[..start],
                        self.id(native),
                        &line[end + 1..]
                    )
                } else {
                    line.to_owned()
                }
            } else {
                line.to_owned()
            };
            all_lines.push(rendered);
        }

        if matches!(budget, TextBudget::Unlimited) {
            return (all_lines.join("\n"), None);
        }

        let reserve = 220;
        let cap = budget.limit().saturating_sub(reserve);
        let mut used = 0usize;
        let mut prefix_len = 0usize;
        let mut truncated = false;
        for line in &all_lines {
            let cost = budget.measure(line);
            if used + cost > cap {
                truncated = true;
                break;
            }
            used += cost;
            prefix_len += 1;
        }
        if !truncated {
            return (all_lines.join("\n"), None);
        }
        let full = all_lines.join("\n");
        let prefix = all_lines[..prefix_len].join("\n");
        (prefix, Some(full))
    }
}

impl ComputerUseRuntime {
    fn spill_full_ax(&self, session_id: &str, content: &str) -> Option<PathBuf> {
        let mut guard = self.spills.lock().unwrap();
        let ring = match guard.entry(session_id.to_owned()) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let created = SpillRing::new(session_id).ok()?;
                entry.insert(created)
            }
        };
        ring.write(content).ok()
    }

    pub(crate) fn clear_session(&self, session: &str) {
        self.waits.clear_session(session);
        self.apps
            .lock()
            .unwrap()
            .retain(|(owner, _), _| owner.session_id != session);
        self.desktops.lock().unwrap().retain(|owner, _| {
            owner.session_id != session && owner.transport_session_id != session
        });
        self.spills.lock().unwrap().remove(session);
    }

    pub(crate) async fn invoke(
        &self,
        registry: &ToolRegistry,
        name: &str,
        args: Value,
    ) -> ToolResult {
        match self.invoke_inner(registry, name, args).await {
            Ok(result) | Err(result) => result,
        }
    }

    async fn invoke_inner(
        &self,
        registry: &ToolRegistry,
        name: &str,
        mut args: Value,
    ) -> Result<ToolResult, ToolResult> {
        if name == "cancel_wait" && registry.programmatic_computer_use() {
            let input = args.as_object().ok_or_else(|| {
                error(
                    "invalid_arguments",
                    "Cancellation arguments must be an object.",
                    false,
                )
            })?;
            if input
                .keys()
                .any(|key| !matches!(key.as_str(), "wait_id" | "session"))
            {
                return Err(error(
                    "invalid_arguments",
                    "Unknown cancellation option.",
                    false,
                ));
            }
            self.waits.cancel(&args["wait_id"])?;
            return Ok(ToolResult::default());
        }
        let wait_id = if registry.programmatic_computer_use() && args.get("wait_for").is_some() {
            args.as_object_mut().and_then(|args| args.remove("wait_id"))
        } else {
            None
        };
        let cancel = wait_id
            .as_ref()
            .map(|id| self.waits.register(id))
            .transpose()?;
        if cancel
            .as_ref()
            .is_some_and(wait::Cancellation::is_cancelled)
        {
            return Err(error(
                "call_cancelled",
                "Action cancelled before dispatch.",
                false,
            ));
        }
        let observing = matches!(
            name,
            "get_app" | "get_ax_state" | "get_screenshot" | "get_ax_state_and_screenshot"
        );
        let deliver = if observing && registry.programmatic_computer_use() {
            match args.as_object_mut().and_then(|args| args.remove("deliver")) {
                None => true,
                Some(Value::Bool(deliver)) => deliver,
                _ => {
                    return Err(error(
                        "invalid_arguments",
                        "deliver must be a boolean.",
                        false,
                    ))
                }
            }
        } else {
            true
        };
        validate(name, &args)?;
        if args["scope"] == "desktop" {
            return self.desktop(registry, name, args).await;
        }
        if name == "get_state" {
            authorize_app(name, &args, None, None)?;
        }
        let session = args.get("session").cloned();
        let call = |name: &'static str, mut input: Value| {
            if let Some(session) = &session {
                input["session"] = session.clone();
            }
            Box::pin(registry.invoke_computer_use_native(name, input))
        };
        let list_apps = |running_only: bool| {
            let result = call(
                "list_apps",
                if running_only {
                    json!({"running_only":true})
                } else {
                    json!({})
                },
            );
            async move {
                checked(result.await, false)?
                    .structured_content
                    .and_then(|mut value| {
                        value
                            .get_mut("apps")
                            .filter(|apps| apps.is_array())
                            .map(Value::take)
                    })
                    .ok_or_else(|| {
                        error(
                            "app_not_found",
                            "The driver returned no application inventory.",
                            false,
                        )
                    })
            }
        };
        let mut apps = list_apps(name != "get_state").await?;
        if name == "get_state" {
            let inventory = checked(call("list_windows", json!({})).await, false)?;
            let raw_apps = apps.as_array().into_iter().flatten().collect::<Vec<_>>();
            let raw_windows = inventory
                .structured_content
                .as_ref()
                .and_then(|value| value["windows"].as_array())
                .into_iter()
                .flatten()
                .filter_map(|window| {
                    let app = raw_apps
                        .iter()
                        .find(|app| app["pid"] == window["pid"])
                        .map(|app| identity(app));
                    let title = window["title"].as_str().unwrap_or("");
                    if app.is_none() && title.is_empty() {
                        return None;
                    }
                    Some((app, title.to_owned(), window["minimized"].clone()))
                })
                .collect::<Vec<_>>();
            let titled_apps: HashSet<String> = raw_windows
                .iter()
                .filter(|(_, title, _)| !title.trim().is_empty())
                .filter_map(|(app, _, _)| app.clone())
                .collect();
            let mut kept_app_ids = HashSet::new();
            let mut apps = raw_apps
                .into_iter()
                .filter(|app| should_keep_state_app(app, &titled_apps, cfg!(target_os = "macos")))
                .map(|app| {
                    let id = identity(app);
                    kept_app_ids.insert(id.clone());
                    json!({
                        "id": id,
                        "displayName": app["name"],
                        "isRunning": app["running"],
                    })
                })
                .collect::<Vec<_>>();
            // Put running apps first so large Start-Menu / installed-app lists never
            // push live running apps past inline output truncation limits.
            apps.sort_by_key(|app| if app["isRunning"] == true { 0u8 } else { 1u8 });
            let mut non_running_kept = 0usize;
            apps.retain(|app| {
                if app["isRunning"] == true {
                    return true;
                }
                if non_running_kept < 60 {
                    non_running_kept += 1;
                    true
                } else {
                    false
                }
            });
            let mut seen_empty_window_app = HashSet::new();
            let windows = raw_windows
                .into_iter()
                .filter(|(app, title, _)| {
                    if !title.trim().is_empty() {
                        return true;
                    }
                    let Some(app_id) = app.as_ref() else {
                        return false;
                    };
                    !titled_apps.contains(app_id)
                        && kept_app_ids.contains(app_id)
                        && seen_empty_window_app.insert(app_id.clone())
                })
                .map(|(app, title, minimized)| {
                    json!({"app": app, "title": title, "minimized": minimized})
                })
                .collect::<Vec<_>>();
            let inventory = json!({"windows":windows,"apps":apps});
            return Ok(ToolResult::text(serde_json::to_string(&inventory).unwrap())
                .with_structured(inventory));
        }
        let selector = args
            .get("app")
            .and_then(Value::as_str)
            .ok_or_else(|| error("app_not_found", "Provide an application selector.", false))?;
        let (mut app, preferred_window_id) = if let Some((base_sel, wid)) =
            parse_window_qualified_selector(selector)
        {
            let mut resolved = resolve_app(&apps, base_sel);
            if resolved.as_ref().is_err_and(|err| {
                err.structured_content
                    .as_ref()
                    .is_some_and(|v| v["code"] == "app_not_found")
            }) {
                apps = list_apps(false).await?;
                resolved = resolve_app(&apps, base_sel);
            }
            let base_app = match resolved {
                Ok(found) => found,
                Err(err) => {
                    if let Some((fallback_name, pid)) = parse_pid_qualified_selector(base_sel) {
                        canonical_app_for_pid(&apps, pid).unwrap_or_else(|| {
                            json!({
                                "name": fallback_name,
                                "bundle_id": base_sel,
                                "pid": pid,
                                "running": true,
                            })
                        })
                    } else {
                        return Err(err);
                    }
                }
            };
            (base_app, Some(wid))
        } else {
            // A stopped app or a launcher alias must take precedence over an
            // unrelated window whose title happens to match the selector.
            let mut resolved = resolve_app(&apps, selector);
            if resolved.as_ref().is_err_and(|err| {
                err.structured_content
                    .as_ref()
                    .is_some_and(|v| v["code"] == "app_not_found")
            }) {
                apps = list_apps(false).await?;
                resolved = resolve_app(&apps, selector);
            }
            match resolved {
                Ok(found) => (found, None),
                Err(err)
                    if matches!(
                        err.structured_content
                            .as_ref()
                            .and_then(|v| v.get("code"))
                            .and_then(Value::as_str),
                        Some("app_not_found" | "app_ambiguous")
                    ) =>
                {
                    // Fallback: if selector uniquely matches a running window title
                    // (including "<App> — <Title>" headers or unambiguous document
                    // titles on a multi-window single-process app), bind directly to
                    // that window and owning app.
                    let resolved_by_title =
                        if let Ok(inv) = checked(call("list_windows", json!({})).await, false) {
                            let win_list = inv
                                .structured_content
                                .as_ref()
                                .map(|v| v["windows"].clone())
                                .unwrap_or(Value::Null);
                            resolve_window_by_title(&apps, &win_list, selector)
                        } else {
                            None
                        };
                    resolved_by_title.ok_or(err)?
                }
                Err(err) => return Err(err),
            }
        };
        let owner = crate::tool::current_dispatch_session_identity().ok_or_else(|| {
            error(
                "session_unavailable",
                "A bound driver session is required.",
                false,
            )
        })?;
        let owner_session_id = owner.session_id.clone();
        let state_key = match preferred_window_id {
            Some(wid) => format!("{}#window:{wid}", identity(&app)),
            None => identity(&app),
        };
        let state = self
            .apps
            .lock()
            .unwrap()
            .entry((owner, state_key.clone()))
            .or_default()
            .clone();
        let mut state = state.lock().await;
        let mut launched = false;
        if app["running"] == false || app["pid"].as_u64().unwrap_or(0) == 0 {
            state.invalidate();
            if name != "get_app" {
                return Err(error(
                    "app_not_running",
                    "Actions do not relaunch a stopped app.",
                    false,
                ));
            }
            authorize_app(name, &args, None, None)?;
            let input = build_launch_app_input(
                &app,
                selector,
                cfg!(target_os = "windows"),
                cfg!(target_os = "linux"),
            );
            checked(call("launch_app", input).await, true)?;
            launched = true;
            app = resolve_app(&list_apps(true).await?, selector)?;
        }
        let pid = app["pid"]
            .as_u64()
            .filter(|pid| *pid > 0)
            .ok_or_else(|| error("app_not_running", "The app has no running process.", false))?;
        let readiness_deadline = (observing && name != "get_screenshot")
            .then(|| std::time::Instant::now() + crate::tool::AX_READINESS_BUDGET);
        let call = |name: &'static str, mut input: Value| {
            if let Some(session) = &session {
                input["session"] = session.clone();
            }
            Box::pin(registry.invoke_computer_use_native_with_readiness(
                name,
                input,
                readiness_deadline,
            ))
        };
        let mut windows = checked(
            call("list_windows", json!({"pid":pid,"app_context":true})).await,
            false,
        )?;
        let had_action = if observing {
            state.last_action.take()
        } else {
            None
        };
        if let Some(action) = had_action {
            // UIA and AT-SPI may publish the replacement window later than AX.
            let (limit_ms, quiet_polls, min_ms) = if cfg!(target_os = "macos") {
                (250, 1, 100)
            } else {
                (400, 2, 200)
            };
            let deadline = action + Duration::from_millis(limit_ms);
            let mut quiet = 0;
            while std::time::Instant::now() < deadline {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                let next = checked(
                    call("list_windows", json!({"pid":pid,"app_context":true})).await,
                    false,
                )?;
                if next.structured_content == windows.structured_content {
                    quiet += 1;
                } else {
                    quiet = 0;
                }
                windows = next;
                if quiet >= quiet_polls && action.elapsed() >= Duration::from_millis(min_ms) {
                    break;
                }
            }
        }
        if name == "wait_for" {
            authorize_app(name, &args, Some(pid), None)?;
            drop(state);
            let mut request = json!({"condition":args["condition"]});
            if let Some(timeout) = args.get("timeout_ms") {
                request["timeout_ms"] = timeout.clone();
            }
            let request = wait::Request::parse(request)?;
            let baseline = wait::baseline(registry, pid, session.as_ref(), &request).await?;
            let result = wait::run(
                registry,
                pid,
                session.as_ref(),
                &request,
                baseline,
                args["condition"].clone(),
            )
            .await?;
            return Ok(ToolResult::text(wait::status(&result)).with_structured(result));
        }
        let mut window = state.select_window(
            pid,
            &windows
                .structured_content
                .as_ref()
                .map(|value| value["windows"].clone())
                .unwrap_or(Value::Null),
            preferred_window_id,
        )?;
        let (pid, mut window_id) = state.window.expect("selected window");
        if state.shot.is_some_and(|shot| !shot.matches(&window)) {
            state.shot = None;
            state.shot_failure = Some("window_resized");
        }
        authorize_app(name, &args, Some(pid), Some(window_id))?;
        if observing {
            let budget = if let Some(explicit) = args.get("max_text_chars").and_then(Value::as_u64)
            {
                if !(512..=1000000).contains(&explicit) {
                    return Err(error(
                        "invalid_arguments",
                        "max_text_chars must be between 512 and 1000000.",
                        false,
                    ));
                }
                TextBudget::Chars(explicit as usize)
            } else if !deliver {
                // Hidden reads stay in the caller's memory. Native capture
                // limits still apply; only inline text truncation is skipped.
                TextBudget::Unlimited
            } else {
                TextBudget::Bytes(DEFAULT_INLINE_TEXT_BYTES)
            };
            let screenshot_only = name == "get_screenshot";
            let mut input = json!({"pid":pid,"window_id":window_id,"app_context":true,
                "include_screenshot":name == "get_screenshot" || name == "get_ax_state_and_screenshot",
                "include_accessibility":!screenshot_only});
            if !screenshot_only {
                let full = name == "get_app" && !state.bound_once
                    || args["force_full"] == true
                    || state.delivered_revision.is_none()
                    || !deliver;
                input["observation_revision"] = json!({"version":1,
                    "serializer_version":crate::observation_revision::ACCESSIBILITY_SERIALIZER_VERSION,
                    "projection_version":crate::observation_revision::APP_ACCESSIBILITY_PROJECTION_VERSION,
                    "force_full":full,"pin":deliver});
                if !full {
                    input["observation_revision"]["base_revision_id"] =
                        json!(state.delivered_revision);
                }
                for field in ["max_elements", "max_depth"] {
                    if let Some(value) = args.get(field) {
                        input[field] = value.clone();
                    }
                }
            }
            let mut observed = checked(call("get_window_state", input.clone()).await, false)?;
            let needs_action_settle = had_action.is_some()
                && !screenshot_only
                && name != "get_app"
                && observed.structured_content.as_ref().is_some_and(|s| {
                    let no_change = s["observation_revision"]["mode"].as_str() == Some("no_change");
                    let partial_ax = cfg!(target_os = "macos")
                        && s["observation_nodes"]
                            .as_array()
                            .is_some_and(|nodes| !nodes.is_empty());
                    no_change || (s["capture_complete"] == false && !partial_ax)
                });
            if needs_action_settle {
                let retries: &[u64] = if cfg!(target_os = "macos") {
                    &[150]
                } else {
                    &[150, 250, 350]
                };
                for &delay_ms in retries {
                    if cancel
                        .as_ref()
                        .is_some_and(wait::Cancellation::is_cancelled)
                    {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                    if let Ok(next_windows) = checked(
                        call("list_windows", json!({"pid":pid,"app_context":true})).await,
                        false,
                    ) {
                        if let Ok(next_window) = state.select_window(
                            pid,
                            &next_windows
                                .structured_content
                                .as_ref()
                                .map(|value| value["windows"].clone())
                                .unwrap_or(Value::Null),
                            preferred_window_id,
                        ) {
                            let (next_pid, next_wid) = state.window.expect("selected window");
                            if next_pid == pid && next_wid != window_id {
                                authorize_app(name, &args, Some(pid), Some(next_wid))?;
                                window = next_window;
                                window_id = next_wid;
                                input["window_id"] = json!(window_id);
                            } else if next_wid == window_id {
                                window = next_window;
                            }
                        }
                    }
                    if let Ok(next_obs) =
                        checked(call("get_window_state", input.clone()).await, false)
                    {
                        let settled = next_obs.structured_content.as_ref().is_some_and(|s| {
                            s["observation_revision"]["mode"].as_str() != Some("no_change")
                                && s["capture_complete"] != false
                        });
                        observed = next_obs;
                        if settled {
                            break;
                        }
                    }
                }
            }
            if launched
                && !screenshot_only
                && observed
                    .structured_content
                    .as_ref()
                    .is_some_and(|s| s["capture_complete"] == false)
            {
                let settle_deadline =
                    std::time::Instant::now() + std::time::Duration::from_millis(2500);
                while std::time::Instant::now() < settle_deadline
                    && !cancel
                        .as_ref()
                        .is_some_and(wait::Cancellation::is_cancelled)
                {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    if let Ok(next_windows) = checked(
                        call("list_windows", json!({"pid":pid,"app_context":true})).await,
                        false,
                    ) {
                        if let Ok(next_window) = state.select_window(
                            pid,
                            &next_windows
                                .structured_content
                                .as_ref()
                                .map(|value| value["windows"].clone())
                                .unwrap_or(Value::Null),
                            preferred_window_id,
                        ) {
                            let (next_pid, next_wid) = state.window.expect("selected window");
                            if next_pid == pid && next_wid != window_id {
                                authorize_app(name, &args, Some(pid), Some(next_wid))?;
                                window = next_window;
                                window_id = next_wid;
                                input["window_id"] = json!(window_id);
                            } else if next_wid == window_id {
                                window = next_window;
                            }
                        }
                    }
                    if let Ok(next_obs) =
                        checked(call("get_window_state", input.clone()).await, false)
                    {
                        let done = next_obs
                            .structured_content
                            .as_ref()
                            .is_some_and(|s| s["capture_complete"] != false);
                        observed = next_obs;
                        if done {
                            break;
                        }
                    }
                }
            }
            let structured = observed
                .structured_content
                .as_ref()
                .cloned()
                .unwrap_or_default();
            let raw = structured["tree_markdown"].as_str();
            if !screenshot_only && raw.is_none() {
                return Err(error(
                    "accessibility_unavailable",
                    "The driver returned no accessible window state.",
                    false,
                ));
            }
            let requested_image = screenshot_only || name == "get_ax_state_and_screenshot";
            let captured_shot = observed
                .content
                .iter()
                .any(|part| matches!(part, Content::Image { .. }))
                .then(|| ShotFrame::from_capture(&structured, &window))
                .flatten()
                .filter(|_| structured["screenshot_frame_valid"] != false);
            if screenshot_only && captured_shot.is_none() {
                state.shot = None;
                state.shot_failure = Some("screenshot_failed");
                return Err(error(
                    "screenshot_unavailable",
                    "The driver could not establish a current image frame.",
                    false,
                ));
            }
            let mut next = state.clone();
            if !screenshot_only {
                let lineage = structured["observation_revision"]["lineage_id"]
                    .as_str()
                    .map(str::to_owned);
                if next.lineage != lineage || lineage.is_none() {
                    next.ids.clear();
                    next.tokens.clear();
                    next.delivered_revision = None;
                    if lineage.is_some() && next.lineage.is_some() {
                        next.shot = None;
                        next.bound_once = false;
                    }
                }
                next.lineage = lineage;
                // Keep previously displayed tokens alive across silent (`emit: false`) reads
                // within the same window lineage so scripts can either click a newly read ID
                // or continue using previously displayed IDs without cross-turn `id_missing`.
                if deliver {
                    next.tokens.clear();
                }
                for element in structured["elements"].as_array().into_iter().flatten() {
                    if let Some((native, token)) = element["element_id"]
                        .as_u64()
                        .or_else(|| element["element_index"].as_u64())
                        .zip(element["element_token"].as_str())
                    {
                        let id = next.id(native);
                        next.tokens.insert(id, token.to_owned());
                    }
                }
                if deliver {
                    next.delivered_revision = structured["observation_revision"]["revision_id"]
                        .as_str()
                        .map(str::to_owned);
                }
            }
            if requested_image {
                next.shot = captured_shot;
                next.shot_failure = captured_shot.is_none().then_some("screenshot_failed");
            }
            let mode = structured["observation_revision"]["mode"]
                .as_str()
                .unwrap_or("full");
            let (mut body, spilled_path) = if screenshot_only {
                ("Window screenshot.".to_owned(), None)
            } else {
                let (rendered, full_overflow) =
                    next.render_with_budget(raw.unwrap_or_default(), budget);
                if let Some(full_text) = full_overflow {
                    let saved = self.spill_full_ax(&owner_session_id, &full_text);
                    let footer = match &saved {
                        Some(path) => format!(
                            "Text truncated. Full AX snapshot saved to: {} (IDs valid only until next observation).",
                            path.display()
                        ),
                        None => "Text truncated.".to_owned(),
                    };
                    let combined = if rendered.is_empty() {
                        footer
                    } else {
                        format!("{rendered}\n{footer}")
                    };
                    (combined, saved)
                } else {
                    (rendered, None)
                }
            };
            // Preserve delivered_revision even when inline text is truncated:
            // subsequent unchanged observations return `(no change)` and localized
            // updates return compact diffs instead of looping full snapshots.
            let screenshot_error = structured["screenshot_error"]
                .as_str()
                .unwrap_or("The driver could not establish a current image frame.");
            if requested_image && captured_shot.is_none() {
                body = format!("Screenshot unavailable: {screenshot_error}. Take a screenshot before using coordinates.\n{body}");
            } else if name == "get_app" && state.bound_once && mode == "no_change" {
                body = "(no change)".into();
            }
            let exact = &structured["background_input"]["exact_window"];
            let ax_unresolved = exact["status"] == "ax_unresolved"
                && exact["pid"].as_u64() == Some(pid)
                && exact["window_id"].as_u64() == Some(window_id);
            if !screenshot_only && structured["capture_complete"] == false {
                let note = if ax_unresolved {
                    "Accessibility capture is incomplete."
                } else {
                    "Accessibility capture is incomplete; only current captured IDs are actionable. Use a screenshot or a larger capture budget if needed."
                };
                body = format!("{note}\n{body}");
            }
            if ax_unresolved {
                body = format!("Observation only: accessibility could not identify this exact window. Background input, including coordinate clicks, is currently refused.\n{body}");
            }
            if let Some(note) = structured["off_space_staleness"].as_str() {
                body = format!("{note}\n{body}");
            }
            let title = window["title"].as_str().unwrap_or_default();
            let mut metadata =
                json!({"app":state_key,"name":app["name"],"window":title,"mode":mode});
            if let Some(path) = &spilled_path {
                metadata["full_ax_path"] = json!(path.display().to_string());
            }
            if requested_image {
                metadata["screenshot_available"] = json!(captured_shot.is_some());
                if captured_shot.is_none() {
                    metadata["screenshot_error"] = json!(screenshot_error);
                }
            }
            for field in ["on_current_space", "off_space_staleness"] {
                if let Some(value) = structured.get(field) {
                    metadata[field] = value.clone();
                }
            }
            let mut result = ToolResult::text(format!(
                "{} — {title} ({mode})\n{body}",
                app["name"].as_str().unwrap_or(selector)
            ))
            .with_structured(metadata);
            result.content.extend(
                observed.content.into_iter().filter(|part| {
                    captured_shot.is_some() && matches!(part, Content::Image { .. })
                }),
            );
            compress_large_png_images(&mut result)?;
            if name == "get_app" && deliver {
                next.bound_once = true;
            }
            *state = next;
            return Ok(result);
        }
        if let Some(element) = args.get("element") {
            let Some(token) = element
                .as_u64()
                .and_then(|id| state.tokens.get(&id))
                .cloned()
            else {
                state.delivered_revision = None;
                return Err(error(
                    "element_stale",
                    "The ID is not actionable in this window's current observation.",
                    false,
                ));
            };
            let mut input = args.clone();
            input["element_token"] = json!(token);
            let result = self
                .act(registry, name, input, pid, window_id, cancel.as_ref())
                .await;
            if let Err(err) = &result {
                if err
                    .structured_content
                    .as_ref()
                    .and_then(|v| v["code"].as_str())
                    .is_some_and(|code| {
                        matches!(code, "element_stale" | "element_outside_target_window")
                    })
                {
                    state.delivered_revision = None;
                }
            } else {
                state.last_action = Some(std::time::Instant::now());
            }
            return result;
        }
        if name == "drag" || args.get("x").is_some() || args.get("y").is_some() {
            if state.shot.is_none() {
                let reason = state.shot_failure.unwrap_or("no_screenshot");
                return Err(error(
                    "screenshot_required",
                    match reason {
                        "window_resized" => "The window was resized since the last screenshot. Take a new screenshot before using coordinates.",
                        "screenshot_failed" => "The latest screenshot failed. Take a screenshot before using coordinates.",
                        _ => "No screenshot of this window yet. Take a screenshot before using coordinates.",
                    },
                    false,
                ));
            }
            if name != "drag" && (args["x"].as_f64().is_none() || args["y"].as_f64().is_none()) {
                return Err(error(
                    "invalid_arguments",
                    "Provide both x and y screenshot coordinates.",
                    false,
                ));
            }
        } else if matches!(
            name,
            "click"
                | "double_click"
                | "right_click"
                | "set_value"
                | "select_text"
                | "perform_secondary_action"
        ) {
            return Err(error(
                "element_stale",
                "Provide a current element ID or screenshot point.",
                false,
            ));
        }
        if let Some(shot) = state.shot {
            if name == "drag" || args.get("x").is_some() || args.get("y").is_some() {
                args["coordinate_frame"] = shot.native_frame();
            }
        }
        let result = self
            .act(registry, name, args, pid, window_id, cancel.as_ref())
            .await;
        if result.is_ok() {
            state.last_action = Some(std::time::Instant::now());
        }
        result
    }

    async fn act(
        &self,
        registry: &ToolRegistry,
        name: &str,
        mut input: Value,
        pid: u64,
        window_id: u64,
        cancel: Option<&wait::Cancellation<'_>>,
    ) -> Result<ToolResult, ToolResult> {
        let target = input
            .get("element")
            .map(Value::to_string)
            .unwrap_or_else(|| "window".into());
        let wait = input
            .as_object_mut()
            .expect("object input")
            .remove("wait_for");
        let request = wait.clone().map(wait::Request::parse).transpose()?;
        input.as_object_mut().unwrap().remove("app");
        input.as_object_mut().unwrap().remove("element");
        input["pid"] = json!(pid);
        input["window_id"] = json!(window_id);
        if let Some(native) = registry.get_def(name) {
            for (key, value) in [
                ("app_context", json!(true)),
                ("delivery_mode", json!("background")),
            ] {
                if native.input_schema["properties"].get(key).is_some() {
                    input[key] = value;
                }
            }
        }
        if name == "click" {
            if let Some(key) = input.as_object_mut().unwrap().remove("key") {
                input["modifier"] = if key.is_string() { json!([key]) } else { key };
            }
        }
        let read_input = action::read_input(name, &input);
        let before = if let Some(read) = &read_input {
            action::read(registry, read, Duration::from_millis(100)).await
        } else {
            Value::Null
        };
        let expected = action::Expected::for_action(name, &input, &before);
        let baseline = if let Some(request) = &request {
            Some(
                wait::cancellable(
                    cancel,
                    wait::baseline(registry, pid, input.get("session"), request),
                )
                .await?,
            )
        } else {
            None
        };
        if cancel.is_some_and(wait::Cancellation::is_cancelled) {
            return Err(error(
                "call_cancelled",
                "Action cancelled before dispatch.",
                false,
            ));
        }
        let mut result = Box::pin(registry.invoke_computer_use_native(name, input.clone())).await;
        let refusal = result.structured_content.as_ref();
        if cfg!(any(target_os = "windows", target_os = "linux"))
            && result.is_error == Some(true)
            && refusal.is_some_and(|value| {
                matches!(
                    value["code"].as_str(),
                    Some("background_unavailable" | "background_occluded")
                ) && value["sent"] == false
            })
        {
            input["delivery_mode"] = json!("foreground");
            result = Box::pin(registry.invoke_computer_use_native(name, input.clone())).await;
        }
        let confirmed = result
            .action_record
            .as_ref()
            .is_some_and(|record| record.effect == crate::action_record::ActionEffect::Confirmed);
        // An AX echo on a web surface is not independent confirmation.
        // Do not turn an explicit native trust refusal into a confirmed write.
        let native_set_value_readback = name == "set_value"
            && result.structured_content.as_ref().is_some_and(|v| {
                v["path"] == "ax"
                    && (v["verified"] == true || v["escalation"]["recommended"] == "px")
            });
        let readback = if result.is_error != Some(true)
            && !confirmed
            && !native_set_value_readback
            && before["readback_timed_out"] != true
        {
            if let (Some(read), Some(expected)) = (&read_input, &expected) {
                action::verify(registry, read, expected).await
            } else {
                action::Readback::default()
            }
        } else {
            action::Readback::default()
        };
        let mut output = action::acknowledge(name, &target, result, readback)?;
        if let (Some(request), Some(baseline)) = (&request, baseline) {
            let condition = wait.unwrap()["condition"].clone();
            let waited = match wait::cancellable(
                cancel,
                wait::run(
                    registry,
                    pid,
                    input.get("session"),
                    request,
                    baseline,
                    condition,
                ),
            )
            .await
            {
                Ok(waited) => waited,
                Err(failure) => {
                    let reason = format!("{}\n{}", text(&output), text(&failure))
                        .trim()
                        .to_owned();
                    let structured = output.structured_content.as_mut().unwrap();
                    structured["code"] = failure
                        .structured_content
                        .as_ref()
                        .map(|s| s["code"].clone())
                        .unwrap_or(json!("observation_unavailable"));
                    structured["reason"] = json!(reason);
                    structured["next"] = json!("Observe before retrying.");
                    output.content = vec![Content::text(reason)];
                    output.is_error = Some(true);
                    return Err(output);
                }
            };
            let mut body = text(&output);
            let structured = output.structured_content.as_mut().unwrap();
            if waited["met"] == true {
                if let Some(advisory) = structured.get_mut("advisory") {
                    *advisory = json!(format!(
                        "{} (wait condition met)",
                        advisory.as_str().unwrap_or_default()
                    ));
                    body = advisory.as_str().unwrap().into();
                }
            }
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(&wait::status(&waited));
            structured["wait"] = waited;
            output.content = vec![Content::text(body)];
        }
        Ok(output)
    }

    async fn desktop(
        &self,
        registry: &ToolRegistry,
        name: &str,
        mut input: Value,
    ) -> Result<ToolResult, ToolResult> {
        authorize_app(name, &input, None, None)?;
        let owner = crate::tool::current_dispatch_session_identity().ok_or_else(|| {
            error(
                "session_unavailable",
                "A bound driver session is required.",
                false,
            )
        })?;
        let state = self
            .desktops
            .lock()
            .unwrap()
            .entry(owner)
            .or_default()
            .clone();
        let mut frame = state.lock().await;
        let session = input.get("session").cloned();
        let session_args = || {
            session
                .as_ref()
                .map_or_else(|| json!({}), |id| json!({"session":id}))
        };
        if name == "get_screenshot" {
            *frame = None;
            let mut result = checked(
                Box::pin(registry.invoke_computer_use_native("get_desktop_state", session_args()))
                    .await,
                false,
            )?;
            // Keep native pixel coordinates while fitting MCP & Node REPL image budgets.
            compress_large_png_images(&mut result)?;
            let captured = result
                .structured_content
                .as_ref()
                .and_then(DesktopFrame::from_capture)
                .filter(|_| {
                    result
                        .content
                        .iter()
                        .any(|part| matches!(part, Content::Image { .. }))
                })
                .ok_or_else(|| {
                    error(
                        "screenshot_unavailable",
                        "The driver returned no valid desktop image geometry.",
                        false,
                    )
                })?;
            *frame = Some(captured);
            return Ok(result);
        }
        if matches!(
            name,
            "click" | "double_click" | "right_click" | "scroll" | "drag"
        ) {
            let captured = frame.ok_or_else(|| {
                error(
                    "screenshot_required",
                    "Observe cua.desktop.getScreenshot() before using desktop coordinates.",
                    false,
                )
            })?;
            let geometry = checked(
                Box::pin(registry.invoke_computer_use_native("get_screen_size", session_args()))
                    .await,
                false,
            )?;
            let geometry = geometry.structured_content.unwrap_or_default();
            if geometry["width"].as_f64() != Some(captured.screen[0])
                || geometry["height"].as_f64() != Some(captured.screen[1])
                || geometry["scale_factor"].as_f64().unwrap_or(1.0) != captured.scale
            {
                *frame = None;
                return Err(error(
                    "screenshot_required",
                    "Display geometry changed. Observe a fresh desktop screenshot.",
                    false,
                ));
            }
            if name == "drag" {
                captured.map(&mut input, "from_x", "from_y")?;
                captured.map(&mut input, "to_x", "to_y")?;
            } else {
                captured.map(&mut input, "x", "y")?;
            }
        }
        if name == "click" {
            if let Some(key) = input.as_object_mut().unwrap().remove("key") {
                input["modifier"] = if key.is_string() { json!([key]) } else { key };
            }
        }
        let native = match name {
            "double_click" => {
                input["count"] = json!(2);
                "click"
            }
            "right_click" => {
                input["button"] = json!("right");
                "click"
            }
            _ => name,
        };
        action::acknowledge(
            name,
            "desktop",
            Box::pin(registry.invoke_computer_use_native(native, input)).await,
            action::Readback::default(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authorization::PermissionMode;
    use crate::session_authorization::{SessionAuthorizationRegistry, SessionModeCeiling};
    use crate::tool::TrustedInvocationEvidence;
    use std::time::Duration;

    #[test]
    fn flat_schema_keeps_target_and_modifier_validation() {
        for args in [json!({}), json!({"app":"Fixture","scope":"desktop"})] {
            let refusal = validate("click", &args).unwrap_err();
            assert_eq!(refusal.structured_content.unwrap()["sent"], false);
        }
        for key in [json!("shift"), json!(["ctrl", "shift"])] {
            assert!(validate("click", &json!({"app":"Fixture","element":1,"key":key})).is_ok());
        }
        assert!(validate("click", &json!({"app":"Fixture","element":1,"key":[7]})).is_err());
        assert!(validate("key_down", &json!({"app":"Fixture","key":"shift"})).is_err());
        assert!(validate("key_down", &json!({"scope":"desktop","key":"shift"})).is_ok());
    }

    #[test]
    fn explicit_dispatch_state_survives_error_classification() {
        let result = ToolResult::computer_use_error(
            "not_settable",
            "native write failed after dispatch",
            true,
        );
        let checked = checked(result, true).unwrap_err();
        assert_eq!(checked.structured_content.unwrap()["sent"], true);
    }

    #[test]
    fn refused_keyboard_recovery_preserves_dispatch_evidence() {
        for explicit_sent in [None, Some(false), Some(true)] {
            let mut structured = json!({
                "code": "same_pid_keyboard_ambiguity",
                "effect": "refused",
            });
            if let Some(sent) = explicit_sent {
                structured["sent"] = json!(sent);
            }
            let result = checked(
                ToolResult::error("Sibling window keyboard target is ambiguous.")
                    .with_structured(structured),
                true,
            )
            .unwrap_err();
            let public = result.structured_content.unwrap();
            assert_eq!(public["code"], "same_pid_keyboard_ambiguity");
            assert_eq!(public["sent"], explicit_sent.unwrap_or(false));
        }
    }

    #[derive(Default)]
    struct Fixture {
        window: Mutex<u64>,
        screen_width: Mutex<u64>,
        off_space: Mutex<bool>,
        input_report: Mutex<Option<Value>>,
        calls: Mutex<Vec<(String, Value)>>,
        readiness: Mutex<Vec<(String, Option<std::time::Instant>)>>,
        desktop_image: Mutex<Option<String>>,
        screenshot_failed: Mutex<bool>,
        window_width: Mutex<u64>,
        revision: std::sync::atomic::AtomicU64,
        tree_text: Mutex<Option<String>>,
        wait_nodes: Mutex<Vec<Value>>,
        extra_windows: Mutex<Vec<Value>>,
        extra_apps: Mutex<Vec<Value>>,
        incomplete_window: Mutex<Option<u64>>,
        read_states: Mutex<Vec<Value>>,
    }
    struct Native {
        def: ToolDef,
        fixture: Arc<Fixture>,
    }
    #[async_trait::async_trait]
    impl Tool for Native {
        fn def(&self) -> &ToolDef {
            &self.def
        }
        async fn invoke(&self, args: Value) -> ToolResult {
            self.fixture.readiness.lock().unwrap().push((
                self.def.name.clone(),
                crate::tool::current_ax_readiness_deadline(),
            ));
            self.fixture
                .calls
                .lock()
                .unwrap()
                .push((self.def.name.clone(), args.clone()));
            let window = *self.fixture.window.lock().unwrap();
            match self.def.name.as_str() {
                "get_desktop_state" => {
                    let mut result = ToolResult::text("desktop").with_structured(json!({"platform":"macos","display":"primary","screenshot_mime_type":"image/png","screenshot_width":2000,"screenshot_height":1000,"screen_width":1000,"screen_height":500,"scale_factor":2.0}));
                    result.content.push(Content::image_png(self.fixture.desktop_image.lock().unwrap().clone().unwrap_or_else(|| "AQ==".into()))); result
                },
                "get_screen_size" => ToolResult::text("geometry").with_structured(json!({"width":*self.fixture.screen_width.lock().unwrap(),"height":500,"scale_factor":2.0})),
                "list_apps" => {
                    let mut apps = vec![json!({
                        "name":"Fixture", "bundle_id":"org.qwen.fixture", "launch_path":"/Applications/Fixture.app", "pid":42,"running":true,
                    })];
                    apps.extend(self.fixture.extra_apps.lock().unwrap().iter().cloned());
                    if args["running_only"] == true {
                        apps.retain(|app| app["running"] == true);
                    }
                    ToolResult::text("").with_structured(json!({"apps":apps}))
                }
                "list_windows" => {
                    let mut windows = vec![json!({
                        "pid":42,"window_id":window,"title":"Fixture window","is_app_target":true,"z_index":1,"bounds":{"width":*self.fixture.window_width.lock().unwrap(),"height":600},
                    })];
                    windows.extend(self.fixture.extra_windows.lock().unwrap().iter().cloned());
                    ToolResult::text("").with_structured(json!({"windows":windows}))
                },
                "read_element_state" => {
                    let mut reads = self.fixture.read_states.lock().unwrap();
                    ToolResult::text("").with_structured(if reads.len() > 1 { reads.remove(0) } else { reads.first().cloned().unwrap_or(json!({"readable":false})) })
                },
                "get_window_state" => {
                    if args["_observation_only"] == true {
                        if args["window_id"].as_u64() == *self.fixture.incomplete_window.lock().unwrap() {
                            return ToolResult::text("").with_structured(json!({"capture_complete":false,"degraded":true}));
                        }
                        let mut nodes = self.fixture.wait_nodes.lock().unwrap();
                        return ToolResult::text("").with_structured(json!({"capture_complete":true,"observation_nodes":if nodes.len()>1 { nodes.remove(0) } else { nodes.first().cloned().unwrap_or(json!([])) }}));
                    }
                    let revision = self.fixture.revision.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    let mut metadata = json!({
                        "screenshot_scale":1.0,"capture_complete":true,
                        "window_bounds":{"width":*self.fixture.window_width.lock().unwrap(),"height":600},
                        "observation_revision":{"capability":"accessibility.observation_revision.v1","version":1,"serializer_version":"test","projection_version":"test","base_revision_id":args["observation_revision"]["base_revision_id"],"lineage_id":"fixture-lineage","revision_id":format!("r{revision}"),"mode":if args.get("observation_revision").is_none() || args["observation_revision"]["force_full"]==true { "full" } else { "no_change" }},
                        "tree_markdown":self.fixture.tree_text.lock().unwrap().as_deref().unwrap_or("[100] button Save"), "elements":[{"element_id":100,"element_token":"native-token"}],
                    });
                    if let Some(report) = self.fixture.input_report.lock().unwrap().as_ref() {
                        metadata["background_input"] = report.clone();
                    }
                    if Some(window) == *self.fixture.incomplete_window.lock().unwrap() {
                        metadata["capture_complete"] = json!(false);
                    }
                    if *self.fixture.off_space.lock().unwrap() {
                        metadata["on_current_space"] = json!(false);
                        metadata["off_space_staleness"] = json!("This read may show an older state.");
                    }
                    let mut result = ToolResult::text("").with_structured(metadata);
                    if args["include_screenshot"] == true && !*self.fixture.screenshot_failed.lock().unwrap() {
                        result.content.push(Content::image_png("AQ==".into()));
                    }
                    result
                },
                _ => ToolResult::text("dispatched"),
            }
        }
    }
    fn setup() -> (
        ToolRegistry,
        Arc<Fixture>,
        Arc<crate::session_authorization::EffectiveAuthorizationContext>,
    ) {
        let fixture = Arc::new(Fixture {
            window: Mutex::new(7),
            screen_width: Mutex::new(1000),
            window_width: Mutex::new(800),
            ..Default::default()
        });
        let mut registry = ToolRegistry::new();
        for name in [
            "list_apps",
            "list_windows",
            "get_window_state",
            "get_desktop_state",
            "get_screen_size",
            "click",
            "type_text",
        ] {
            registry.register(Box::new(Native {
                def: ToolDef { name:name.into(), description:"fixture".into(),
                    input_schema:json!({"type":"object","properties":{"pid":{"type":"integer"},"window_id":{"type":"integer"},"delivery_mode":{"type":"string"},"app_context":{"type":"boolean"}}}),
                    read_only:name.starts_with("list_") || name == "get_window_state", destructive:false,idempotent:false,open_world:false,
                }, fixture:fixture.clone(),
            }));
        }
        registry.register_internal(Box::new(Native {
            def: ToolDef {
                name: "read_element_state".into(),
                description: "fixture readback".into(),
                input_schema: json!({"type":"object"}),
                read_only: true,
                destructive: false,
                idempotent: true,
                open_world: false,
            },
            fixture: fixture.clone(),
        }));
        registry.enable_computer_use();
        let ceiling = SessionModeCeiling::for_trusted_sessions(
            [PermissionMode::Standard],
            false,
            Duration::from_secs(60),
            Duration::from_secs(30),
        )
        .unwrap();
        let context = SessionAuthorizationRegistry::with_ceiling(ceiling)
            .compatibility_context(PermissionMode::Standard, None)
            .unwrap();
        (registry, fixture, context)
    }
    async fn call(
        registry: &ToolRegistry,
        context: Arc<crate::session_authorization::EffectiveAuthorizationContext>,
        name: &str,
        args: Value,
        transport: &str,
    ) -> ToolResult {
        let evidence = TrustedInvocationEvidence::extract_from_adapter_args(
            &mut json!({"_transport_session_id":transport}),
        );
        registry
            .invoke_with_context_and_evidence(name, args, context, evidence)
            .await
    }
    #[tokio::test]
    async fn hidden_observations_keep_delivered_baseline_and_current_ids() {
        let (mut registry, fixture, context) = setup();
        registry.enable_programmatic_computer_use();
        let first = call(
            &registry,
            context.clone(),
            "get_app",
            json!({"app":"Fixture"}),
            "hidden",
        )
        .await;
        assert_ne!(first.is_error, Some(true), "{}", text(&first));
        for _ in 0..12 {
            let hidden = call(
                &registry,
                context.clone(),
                "get_ax_state",
                json!({"app":"Fixture","deliver":false}),
                "hidden",
            )
            .await;
            assert_eq!(hidden.structured_content.unwrap()["mode"], "full");
        }
        let action = call(
            &registry,
            context.clone(),
            "click",
            json!({"app":"Fixture","element":1}),
            "hidden",
        )
        .await;
        assert_ne!(action.is_error, Some(true), "{}", text(&action));
        let shown = call(
            &registry,
            context,
            "get_app",
            json!({"app":"Fixture"}),
            "hidden",
        )
        .await;
        assert!(text(&shown).contains("(no change)"));
        let calls = fixture.calls.lock().unwrap();
        let reads: Vec<_> = calls
            .iter()
            .filter(|(name, _)| name == "get_window_state")
            .collect();
        assert_eq!(reads[0].1["observation_revision"]["pin"], true);
        assert!(reads[1..13]
            .iter()
            .all(|(_, args)| args["observation_revision"]["pin"] == false));
        assert_eq!(
            reads.last().unwrap().1["observation_revision"]["base_revision_id"],
            "r1"
        );
    }

    #[test]
    fn render_preserves_display_ids_and_reports_truncation_separately() {
        let raw = " [71] Button \"保存\"\n [8] Link \"下载\" focused";
        let (text, truncated) = AppState::default().render(raw, 24000);
        assert!(!truncated);
        assert_eq!(text, " [1] Button \"保存\"\n [2] Link \"下载\" focused");
    }

    #[tokio::test]
    async fn visible_text_truncation_preserves_delivered_baseline_and_spills_full_snapshot() {
        let (mut registry, fixture, context) = setup();
        registry.enable_programmatic_computer_use();
        let ax = |deliver| {
            call(
                &registry,
                context.clone(),
                "get_ax_state",
                json!({"app":"Fixture", "max_text_chars":512, "deliver":deliver}),
                "budget",
            )
        };
        let huge = format!("[100] StaticText \"{}\"", "界".repeat(600));
        *fixture.tree_text.lock().unwrap() = Some(huge.clone());
        let first = ax(true).await;
        let first_text = text(&first);
        assert!(first_text.contains("Text truncated. Full AX snapshot saved to:"));
        let spill_path = first
            .structured_content
            .as_ref()
            .and_then(|v| v["full_ax_path"].as_str())
            .expect("truncated AX must spill full snapshot to session file")
            .to_owned();
        let spilled = std::fs::read_to_string(&spill_path).expect("spilled file readable");
        assert!(spilled.contains(&"界".repeat(600)));

        // Next observation keeps delivered_revision instead of forcing a full-AX loop.
        *fixture.tree_text.lock().unwrap() = None;
        let second = ax(true).await;
        assert!(text(&second).contains("Save"));
        {
            let calls = fixture.calls.lock().unwrap();
            let revisions: Vec<_> = calls
                .iter()
                .filter(|(tool, _)| tool == "get_window_state")
                .map(|(_, args)| &args["observation_revision"])
                .collect();
            assert_eq!(revisions.len(), 2);
            assert_eq!(revisions[0]["force_full"], true);
            assert_eq!(revisions[1]["force_full"], false);
            assert_eq!(revisions[1]["base_revision_id"], "r1");
        }

        // Runtime drop cleans up the spilled snapshot directory automatically.
        drop(registry);
        assert!(!std::path::Path::new(&spill_path).exists());
    }

    #[tokio::test]
    async fn live_lookup_avoids_full_inventory_and_stopped_app_beats_matching_title() {
        let (registry, fixture, context) = setup();
        let live = call(
            &registry,
            context.clone(),
            "get_app",
            json!({"app":"Fixture"}),
            "inventory",
        )
        .await;
        assert_ne!(live.is_error, Some(true));
        fixture.extra_apps.lock().unwrap().push(json!({"name":"Fixture window", "bundle_id":"org.example.stopped", "running":false, "pid":0}));
        let stopped = call(
            &registry,
            context,
            "get_ax_state",
            json!({"app":"Fixture window"}),
            "inventory",
        )
        .await;
        let result = stopped.structured_content.unwrap();
        assert_eq!(result["code"], "app_not_running");
        assert_eq!(result["sent"], false);
        let calls = fixture.calls.lock().unwrap();
        let queries: Vec<_> = calls
            .iter()
            .filter(|(tool, _)| tool == "list_apps")
            .map(|(_, args)| args["running_only"] == true)
            .collect();
        assert_eq!(queries, [true, true, false]);
        assert!(!calls.iter().any(|(tool, _)| tool == "launch_app"));
    }

    #[tokio::test]
    async fn hidden_js_read_without_explicit_budget_returns_full_ax_without_spill() {
        let (mut registry, fixture, context) = setup();
        registry.enable_programmatic_computer_use();
        let huge = format!("[100] StaticText \"{}\"", "界".repeat(20_000));
        *fixture.tree_text.lock().unwrap() = Some(huge);
        let hidden = call(
            &registry,
            context.clone(),
            "get_ax_state",
            json!({"app":"Fixture", "deliver":false}),
            "hidden-full",
        )
        .await;
        let hidden_text = text(&hidden);
        assert!(hidden_text.contains(&"界".repeat(20_000)));
        assert!(!hidden_text.contains("Text truncated."));
        assert!(hidden
            .structured_content
            .as_ref()
            .and_then(|v| v["full_ax_path"].as_str())
            .is_none());
        let bounded = call(
            &registry,
            context,
            "get_ax_state",
            json!({"app":"Fixture", "deliver":false, "max_text_chars":512}),
            "hidden-full",
        )
        .await;
        assert!(text(&bounded).contains("Text truncated."));
        assert!(bounded.structured_content.unwrap()["full_ax_path"].is_string());
    }

    #[tokio::test]
    async fn quiet_read_preserves_previously_displayed_element_tokens() {
        let (mut registry, fixture, context) = setup();
        registry.enable_programmatic_computer_use();
        let first = call(
            &registry,
            context.clone(),
            "get_app",
            json!({"app":"Fixture"}),
            "quiet-merge",
        )
        .await;
        assert_ne!(first.is_error, Some(true));
        // Perform a silent read (`deliver: false`) whose elements list omits the original ID 1.
        *fixture.tree_text.lock().unwrap() = Some(" [99] Button \"Other\"".to_owned());
        let silent = call(
            &registry,
            context.clone(),
            "get_ax_state",
            json!({"app":"Fixture", "deliver": false}),
            "quiet-merge",
        )
        .await;
        assert_ne!(silent.is_error, Some(true));
        // Clicking the previously displayed ID 1 still resolves cleanly instead of `element_stale`.
        let clicked = call(
            &registry,
            context.clone(),
            "click",
            json!({"app":"Fixture", "element": 1}),
            "quiet-merge",
        )
        .await;
        assert_ne!(clicked.is_error, Some(true));
    }

    #[tokio::test]
    async fn quiet_bind_does_not_count_as_first_delivered_get_app() {
        let (mut registry, fixture, context) = setup();
        registry.enable_programmatic_computer_use();
        for deliver in [false, true] {
            let result = call(
                &registry,
                context.clone(),
                "get_app",
                json!({"app":"Fixture","deliver":deliver}),
                "quiet",
            )
            .await;
            assert_ne!(result.is_error, Some(true));
            assert_eq!(result.structured_content.unwrap()["mode"], "full");
        }
        assert_eq!(
            fixture
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(name, _)| name == "get_window_state")
                .last()
                .unwrap()
                .1["observation_revision"]["force_full"],
            true
        );
    }

    #[tokio::test]
    async fn combined_screenshot_failure_delivers_ax_and_invalidates_coordinates() {
        let (registry, fixture, context) = setup();
        call(
            &registry,
            context.clone(),
            "get_app",
            json!({"app":"Fixture"}),
            "partial",
        )
        .await;
        call(
            &registry,
            context.clone(),
            "get_screenshot",
            json!({"app":"Fixture"}),
            "partial",
        )
        .await;
        *fixture.screenshot_failed.lock().unwrap() = true;
        let combined = call(
            &registry,
            context.clone(),
            "get_ax_state_and_screenshot",
            json!({"app":"Fixture"}),
            "partial",
        )
        .await;
        assert_ne!(combined.is_error, Some(true), "{}", text(&combined));
        assert_eq!(
            combined.structured_content.as_ref().unwrap()["screenshot_available"],
            false
        );
        assert!(text(&combined).contains("Screenshot unavailable"));
        let click = call(
            &registry,
            context.clone(),
            "click",
            json!({"app":"Fixture","x":1,"y":1}),
            "partial",
        )
        .await;
        assert_eq!(
            click.structured_content.unwrap()["delivery"],
            "not_delivered"
        );
        call(
            &registry,
            context,
            "get_ax_state",
            json!({"app":"Fixture"}),
            "partial",
        )
        .await;
        assert_eq!(
            fixture
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(name, _)| name == "get_window_state")
                .last()
                .unwrap()
                .1["observation_revision"]["base_revision_id"],
            "r3"
        );
    }

    #[tokio::test]
    async fn ax_only_preserves_screenshot_until_window_resize() {
        let (registry, fixture, context) = setup();
        for name in ["get_app", "get_screenshot", "get_ax_state"] {
            let result = call(
                &registry,
                context.clone(),
                name,
                json!({"app":"Fixture"}),
                "frame",
            )
            .await;
            assert_ne!(result.is_error, Some(true), "{}", text(&result));
        }
        let click = call(
            &registry,
            context.clone(),
            "click",
            json!({"app":"Fixture","x":2,"y":3}),
            "frame",
        )
        .await;
        assert_ne!(click.is_error, Some(true), "{}", text(&click));
        *fixture.window_width.lock().unwrap() = 900;
        let click = call(
            &registry,
            context,
            "click",
            json!({"app":"Fixture","x":2,"y":3}),
            "frame",
        )
        .await;
        assert_eq!(
            click.structured_content.as_ref().unwrap()["code"],
            "screenshot_required"
        );
        assert!(text(&click).contains("resized"));
    }

    #[tokio::test]
    async fn wait_uses_change_counts_without_advancing_revision() {
        let (registry, fixture, context) = setup();
        call(
            &registry,
            context.clone(),
            "get_app",
            json!({"app":"Fixture"}),
            "wait",
        )
        .await;
        *fixture.wait_nodes.lock().unwrap() = vec![
            json!([{"role":"text","name":"Done"}]),
            json!([{"role":"text","name":"Done"}]),
            json!([{"role":"text","name":"Done"},{"role":"text","name":"Done"}]),
        ];
        let waited = call(
            &registry,
            context.clone(),
            "wait_for",
            json!({"app":"Fixture","condition":{"text":"Done"},"timeout_ms":1000}),
            "wait",
        )
        .await;
        assert_ne!(waited.is_error, Some(true), "{}", text(&waited));
        assert_eq!(waited.structured_content.unwrap()["met"], true);
        call(
            &registry,
            context,
            "get_ax_state",
            json!({"app":"Fixture"}),
            "wait",
        )
        .await;
        let calls = fixture.calls.lock().unwrap();
        let reads: Vec<_> = calls
            .iter()
            .filter(|(name, _)| name == "get_window_state")
            .collect();
        assert_eq!(
            reads.last().unwrap().1["observation_revision"]["base_revision_id"],
            "r1"
        );
        assert!(reads[1..reads.len() - 1]
            .iter()
            .all(|(_, args)| args.get("observation_revision").is_none()
                && args["_observation_only"] == true));
    }

    #[tokio::test]
    async fn wait_skips_only_hidden_auxiliary_windows() {
        let (registry, fixture, context) = setup();
        *fixture.incomplete_window.lock().unwrap() = Some(8);
        for (on_screen, selected, rejected) in [
            (false, false, false),
            (true, false, true),
            (false, true, true),
        ] {
            *fixture.extra_windows.lock().unwrap() = vec![json!({
                "pid":42,"window_id":8,"z_index":2,"is_on_screen":on_screen,"is_app_target":selected
            })];
            fixture.calls.lock().unwrap().clear();
            let result = call(
                &registry,
                context.clone(),
                "wait_for",
                json!({"app":"Fixture","condition":{"gone":{"text":"Absent"}},"timeout_ms":500}),
                "auxiliary-windows",
            )
            .await;
            if rejected {
                assert_eq!(result.is_error, Some(true));
                assert_eq!(
                    result.structured_content.unwrap()["code"],
                    "observation_unavailable"
                );
            } else {
                assert_ne!(result.is_error, Some(true), "{}", text(&result));
                assert_eq!(result.structured_content.unwrap()["met"], true);
                assert!(!fixture
                    .calls
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(name, args)| name == "get_window_state" && args["window_id"] == 8));
            }
        }
    }

    #[tokio::test]
    async fn wait_timeout_is_not_error_and_action_baseline_precedes_dispatch() {
        let (registry, fixture, context) = setup();
        call(
            &registry,
            context.clone(),
            "get_app",
            json!({"app":"Fixture"}),
            "action-wait",
        )
        .await;
        let result = call(&registry, context, "click", json!({"app":"Fixture","element":1,"wait_for":{"condition":{"text":"Absent"},"timeout_ms":30}}), "action-wait").await;
        assert_ne!(result.is_error, Some(true), "{}", text(&result));
        let result = result.structured_content.unwrap();
        assert_eq!(result["wait"]["met"], false);
        assert!(result.get("advisory").is_some());
        let calls = fixture.calls.lock().unwrap();
        let baseline = calls
            .iter()
            .position(|(name, args)| {
                name == "get_window_state" && args["_observation_only"] == true
            })
            .unwrap();
        let dispatch = calls.iter().position(|(name, _)| name == "click").unwrap();
        assert!(baseline < dispatch);
    }

    #[tokio::test]
    async fn delayed_checkbox_readback_confirms_without_model_observation() {
        let (registry, fixture, context) = setup();
        call(
            &registry,
            context.clone(),
            "get_app",
            json!({"app":"Fixture"}),
            "readback",
        )
        .await;
        *fixture.read_states.lock().unwrap() = vec![
            json!({"role":"AXCheckBox","checked":false}),
            json!({"checked":false}),
            json!({"checked":true}),
        ];
        let started = std::time::Instant::now();
        let result = call(
            &registry,
            context,
            "click",
            json!({"app":"Fixture","element":1}),
            "readback",
        )
        .await;
        assert!(started.elapsed() >= Duration::from_millis(100));
        let output = result.structured_content.unwrap();
        assert_eq!(output["delivery"], "delivered_verified");
        assert!(output.get("advisory").is_none());
        assert!(
            result.content.is_empty(),
            "delivered action without advisory must omit empty text blocks: {:?}",
            result.content
        );
        let calls = fixture.calls.lock().unwrap();
        assert_eq!(
            calls
                .iter()
                .filter(|(name, _)| name == "get_window_state")
                .count(),
            1
        );
        assert_eq!(
            calls
                .iter()
                .filter(|(name, _)| name == "read_element_state")
                .count(),
            3
        );
    }

    #[tokio::test]
    async fn contradictory_readback_waits_boundedly_and_keeps_advisory() {
        let (registry, fixture, context) = setup();
        call(
            &registry,
            context.clone(),
            "get_app",
            json!({"app":"Fixture"}),
            "contradicted",
        )
        .await;
        *fixture.read_states.lock().unwrap() = vec![json!({"role":"AXCheckBox","checked":false})];
        let started = std::time::Instant::now();
        let result = call(
            &registry,
            context,
            "click",
            json!({"app":"Fixture","element":1}),
            "contradicted",
        )
        .await;
        assert!(started.elapsed() >= Duration::from_millis(390));
        assert!(started.elapsed() < Duration::from_secs(2));
        let output = result.structured_content.unwrap();
        assert_eq!(output["delivery"], "delivered_unverified");
        assert_eq!(output["retry"], "unsafe");
        assert!(output["advisory"]
            .as_str()
            .unwrap()
            .contains("state did not match"));
        assert_eq!(
            fixture
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(name, _)| name == "click")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn early_cancel_is_owned_and_refuses_before_native_dispatch() {
        let (mut registry, fixture, context) = setup();
        registry.enable_programmatic_computer_use();
        let cancel = call(
            &registry,
            context.clone(),
            "cancel_wait",
            json!({"wait_id":"early"}),
            "cancel",
        )
        .await;
        assert_ne!(cancel.is_error, Some(true), "{}", text(&cancel));
        let action = json!({"app":"Fixture","text":"x","wait_id":"early","wait_for":{"condition":{"text":"X"},"timeout_ms":5}});
        let result = call(
            &registry,
            context.clone(),
            "type_text",
            action.clone(),
            "cancel",
        )
        .await;
        assert_eq!(
            result.structured_content.unwrap()["delivery"],
            "not_delivered"
        );
        assert!(fixture.calls.lock().unwrap().is_empty());
        let result = call(&registry, context, "type_text", action, "other-owner").await;
        assert_ne!(result.is_error, Some(true), "{}", text(&result));
    }

    #[tokio::test]
    async fn cancellation_reaches_wait_tail_without_app_lock_or_losing_delivery() {
        let (mut registry, fixture, context) = setup();
        registry.enable_programmatic_computer_use();
        call(
            &registry,
            context.clone(),
            "get_app",
            json!({"app":"Fixture"}),
            "tail",
        )
        .await;
        let action = call(
            &registry,
            context.clone(),
            "click",
            json!({"app":"Fixture","element":1,"wait_id":"tail-id","wait_for":{"condition":{"text":"Missing"},"timeout_ms":10000}}),
            "tail",
        );
        let cancel = async {
            for _ in 0..100 {
                if fixture
                    .calls
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(name, _)| name == "click")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            call(
                &registry,
                context,
                "cancel_wait",
                json!({"wait_id":"tail-id"}),
                "tail",
            )
            .await
        };
        let (result, cancelled) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(action, cancel)
        })
        .await
        .unwrap();
        assert_ne!(cancelled.is_error, Some(true));
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["code"], "call_cancelled");
        assert_eq!(structured["sent"], true);
        assert_eq!(structured["retry"], "unsafe");
        assert!(structured.get("advisory").is_some());
    }

    #[tokio::test]
    async fn large_desktop_image_fits_model_budget_without_changing_coordinates() {
        let (registry, fixture, context) = setup();
        let mut seed = 1u32;
        let rgba: Vec<u8> = (0..2000 * 1000)
            .flat_map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                let [r, g, b, _] = seed.to_le_bytes();
                [r, g, b, 255]
            })
            .collect();
        let png = crate::image_utils::encode_rgba_to_png(&rgba, 2000, 1000).unwrap();
        assert!(png.len() > 4 * 1024 * 1024);
        *fixture.desktop_image.lock().unwrap() = Some(BASE64.encode(png));
        let result = call(
            &registry,
            context.clone(),
            "get_screenshot",
            json!({"scope":"desktop"}),
            "large-image",
        )
        .await;
        assert_ne!(result.is_error, Some(true), "{}", text(&result));
        let Content::Image {
            data, mime_type, ..
        } = result
            .content
            .iter()
            .find(|part| matches!(part, Content::Image { .. }))
            .unwrap()
        else {
            unreachable!()
        };
        assert_eq!(mime_type, "image/jpeg");
        let jpeg = BASE64.decode(data).unwrap();
        assert!(jpeg.len() < 4 * 1024 * 1024);
        let decoded = image::load_from_memory(&jpeg).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (2000, 1000));
        let result = call(
            &registry,
            context,
            "click",
            json!({"scope":"desktop","x":1500,"y":600}),
            "large-image",
        )
        .await;
        assert_ne!(result.is_error, Some(true), "{}", text(&result));
        let calls = fixture.calls.lock().unwrap();
        let (_, click) = calls.iter().find(|(name, _)| name == "click").unwrap();
        assert_eq!(
            (click["x"].as_f64(), click["y"].as_f64()),
            (Some(750.0), Some(300.0))
        );
    }
    #[tokio::test]
    async fn ax_observation_shares_one_readiness_deadline_but_input_and_screenshot_do_not_wait() {
        let (registry, fixture, context) = setup();
        let result = call(
            &registry,
            context.clone(),
            "get_app",
            json!({"app":"Fixture"}),
            "readiness",
        )
        .await;
        assert_ne!(result.is_error, Some(true), "{}", text(&result));
        let reads = fixture.readiness.lock().unwrap().clone();
        let selection = reads
            .iter()
            .find(|(name, _)| name == "list_windows")
            .unwrap()
            .1;
        let walk = reads
            .iter()
            .find(|(name, _)| name == "get_window_state")
            .unwrap()
            .1;
        assert!(selection.is_some());
        assert_eq!(selection, walk);
        assert!(reads
            .iter()
            .filter(|(name, _)| name == "list_apps")
            .all(|(_, deadline)| deadline.is_none()));
        for (name, args) in [
            ("click", json!({"app":"Fixture","element":1})),
            ("get_screenshot", json!({"app":"Fixture"})),
        ] {
            fixture.readiness.lock().unwrap().clear();
            let result = call(&registry, context.clone(), name, args, "readiness").await;
            assert_ne!(result.is_error, Some(true), "{}", text(&result));
            assert!(fixture
                .readiness
                .lock()
                .unwrap()
                .iter()
                .all(|(_, deadline)| deadline.is_none()));
        }
        assert!(crate::tool::current_ax_readiness_deadline().is_none());
    }
    #[tokio::test]
    async fn desktop_maps_the_observed_frame_once_and_invalidates_changed_geometry() {
        let (mut registry, fixture, context) = setup();
        registry.set_coordinate_space_normalized(true);
        let result = call(
            &registry,
            context.clone(),
            "click",
            json!({"scope":"desktop","x":1500,"y":600}),
            "desktop-a",
        )
        .await;
        assert_eq!(
            result.structured_content.unwrap()["code"],
            "screenshot_required"
        );
        let result = call(
            &registry,
            context.clone(),
            "get_screenshot",
            json!({"scope":"desktop"}),
            "desktop-a",
        )
        .await;
        assert_ne!(result.is_error, Some(true), "{}", text(&result));
        let result = call(
            &registry,
            context.clone(),
            "click",
            json!({"scope":"desktop","x":1500,"y":600,"key":"shift"}),
            "desktop-a",
        )
        .await;
        assert_ne!(result.is_error, Some(true), "{}", text(&result));
        let action = fixture
            .calls
            .lock()
            .unwrap()
            .iter()
            .find(|(name, _)| name == "click")
            .unwrap()
            .1
            .clone();
        assert_eq!(action["x"], 750.0);
        assert_eq!(action["y"], 300.0);
        assert_eq!(action["modifier"], json!(["shift"]));
        assert!(action.get("pid").is_none());
        let result = call(
            &registry,
            context.clone(),
            "click",
            json!({"scope":"desktop","x":2000,"y":0}),
            "desktop-a",
        )
        .await;
        assert_eq!(
            result.structured_content.unwrap()["code"],
            "invalid_arguments"
        );
        let result = call(
            &registry,
            context.clone(),
            "click",
            json!({"scope":"desktop","x":100,"y":100}),
            "desktop-b",
        )
        .await;
        assert_eq!(
            result.structured_content.unwrap()["code"],
            "screenshot_required"
        );
        *fixture.screen_width.lock().unwrap() = 800;
        let result = call(
            &registry,
            context,
            "click",
            json!({"scope":"desktop","x":100,"y":100}),
            "desktop-a",
        )
        .await;
        assert_eq!(
            result.structured_content.unwrap()["code"],
            "screenshot_required"
        );
        let calls = fixture.calls.lock().unwrap();
        assert_eq!(
            calls
                .iter()
                .filter(|(name, _)| name == "get_desktop_state")
                .count(),
            1
        );
        assert_eq!(calls.iter().filter(|(name, _)| name == "click").count(), 1);
        assert!(!calls
            .iter()
            .any(|(name, _)| matches!(name.as_str(), "list_apps" | "get_window_state")));
    }

    #[tokio::test]
    async fn app_calls_resolve_in_the_driver_and_refuse_stale_ids_before_dispatch() {
        let (registry, fixture, context) = setup();
        let result = call(
            &registry,
            context.clone(),
            "get_app",
            json!({"app":"Fixture"}),
            "a",
        )
        .await;
        assert_ne!(result.is_error, Some(true), "{}", text(&result));
        assert!(text(&result).contains("[1] button Save"));
        assert!(result.structured_content.unwrap().get("elements").is_none());
        let observed = fixture.calls.lock().unwrap().clone();
        assert_eq!(
            observed
                .iter()
                .filter(|(name, _)| name == "get_window_state")
                .count(),
            1
        );
        assert_eq!(observed.last().unwrap().1["include_screenshot"], false);
        assert_eq!(observed.last().unwrap().1["include_accessibility"], true);
        *fixture.window.lock().unwrap() = 8;
        let result = call(
            &registry,
            context.clone(),
            "click",
            json!({"app":"Fixture","element":1}),
            "a",
        )
        .await;
        assert_eq!(
            result.structured_content.as_ref().unwrap()["code"],
            "element_stale"
        );
        assert_eq!(result.structured_content.unwrap()["sent"], false);
        assert!(!fixture
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|(name, _)| name == "click"));
        call(
            &registry,
            context.clone(),
            "get_ax_state",
            json!({"app":"Fixture"}),
            "a",
        )
        .await;
        let result = call(
            &registry,
            context,
            "click",
            json!({"app":"Fixture","element":2}),
            "a",
        )
        .await;
        assert_ne!(result.is_error, Some(true), "{}", text(&result));
        let calls = fixture.calls.lock().unwrap();
        let action = &calls.iter().find(|(name, _)| name == "click").unwrap().1;
        assert_eq!(action["window_id"], 8);
        assert_eq!(action["element_token"], "native-token");
        assert!(action.get("element").is_none());
    }

    #[tokio::test]
    async fn app_observation_preserves_off_space_warning_on_all_observation_routes() {
        let (registry, fixture, context) = setup();
        *fixture.off_space.lock().unwrap() = true;
        for name in [
            "get_app",
            "get_ax_state",
            "get_screenshot",
            "get_ax_state_and_screenshot",
        ] {
            let result = call(
                &registry,
                context.clone(),
                name,
                json!({"app":"Fixture"}),
                "off-space",
            )
            .await;
            assert_ne!(result.is_error, Some(true), "{name}: {}", text(&result));
            assert!(
                text(&result).contains("This read may show an older state."),
                "{name}"
            );
            let metadata = result.structured_content.unwrap();
            assert_eq!(metadata["on_current_space"], false);
            assert_eq!(
                metadata["off_space_staleness"],
                "This read may show an older state."
            );
        }
    }
    #[tokio::test]
    async fn exact_target_hint_preserves_observations_without_extra_calls() {
        let (registry, fixture, context) = setup();
        *fixture.input_report.lock().unwrap() = Some(json!({
            "exact_window":{"status":"ax_unresolved","pid":42,"window_id":7}
        }));
        *fixture.off_space.lock().unwrap() = true;
        *fixture.incomplete_window.lock().unwrap() = Some(7);
        for (name, expected_body) in [
            ("get_app", "[1] button Save"),
            ("get_app", "(no change)"),
            ("get_ax_state", "[1] button Save"),
            ("get_screenshot", "Window screenshot."),
            ("get_ax_state_and_screenshot", "[1] button Save"),
        ] {
            fixture.calls.lock().unwrap().clear();
            let result = call(
                &registry,
                context.clone(),
                name,
                json!({"app":"Fixture"}),
                "exact-target",
            )
            .await;
            let body = text(&result);
            assert_ne!(result.is_error, Some(true), "{name}: {body}");
            assert_eq!(body.matches("Observation only:").count(), 1, "{name}");
            assert!(body
                .contains("Background input, including coordinate clicks, is currently refused."));
            assert!(body.contains("This read may show an older state."));
            assert_eq!(
                body.contains("Accessibility capture is incomplete"),
                name != "get_screenshot"
            );
            assert!(!body.contains("IDs are actionable"));
            assert!(body.contains(expected_body), "{name}: {body}");
            assert_eq!(
                result
                    .content
                    .iter()
                    .any(|part| matches!(part, Content::Image { .. })),
                name.contains("screenshot")
            );
            assert!(result.action_record.is_none());
            let calls = fixture.calls.lock().unwrap();
            assert_eq!(
                calls
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .collect::<Vec<_>>(),
                ["list_apps", "list_windows", "get_window_state"]
            );
            assert_eq!(
                calls[2].1["include_accessibility"],
                name != "get_screenshot"
            );
        }
    }

    #[tokio::test]
    async fn exact_target_hint_does_not_infer_input_status() {
        let (registry, fixture, context) = setup();
        *fixture.off_space.lock().unwrap() = true;
        for report in [
            None,
            Some(json!({"routes":[{"status":"available"}]})),
            Some(json!({"exact_window":{"status":"ax_unresolved","pid":42}})),
            Some(json!({"exact_window":{"status":"ax_unresolved","pid":43,"window_id":7}})),
            Some(json!({"exact_window":{"status":"ax_unresolved","pid":42,"window_id":8}})),
            Some(json!({"exact_window":{"status":"matched","pid":42,"window_id":7}})),
        ] {
            *fixture.input_report.lock().unwrap() = report;
            let result = call(
                &registry,
                context.clone(),
                "get_ax_state",
                json!({"app":"Fixture","force_full":true}),
                "exact-target",
            )
            .await;
            assert_eq!(text(&result), "Fixture — Fixture window (full)\nThis read may show an older state.\n[1] button Save");
        }
    }

    #[tokio::test]
    async fn app_state_is_transport_isolated_and_options_are_checked_before_native_calls() {
        let (registry, fixture, context) = setup();
        call(
            &registry,
            context.clone(),
            "get_app",
            json!({"app":"Fixture"}),
            "a",
        )
        .await;
        let result = call(
            &registry,
            context.clone(),
            "click",
            json!({"app":"Fixture","element":1}),
            "b",
        )
        .await;
        assert_eq!(result.structured_content.unwrap()["code"], "element_stale");
        let before = fixture.calls.lock().unwrap().len();
        let result = call(
            &registry,
            context,
            "click",
            json!({"app":"Fixture","element":1,"delivery_mode":"foreground"}),
            "a",
        )
        .await;
        assert_eq!(
            result.structured_content.unwrap()["code"],
            "invalid_arguments"
        );
        assert_eq!(fixture.calls.lock().unwrap().len(), before);
    }
    #[test]
    fn app_identity_preserves_opaque_windows_launch_arguments_and_rejects_ambiguity() {
        let apps = json!([
            {"name":"Editor","bundle_id":"C:\\Editor.exe","launch_path":"C:\\Editor.exe --Profile ABC"},
            {"name":"Editor","bundle_id":"C:\\Other.exe","launch_path":"C:\\Other.exe"},
        ]);
        assert_eq!(identity(&apps[0]), "C:\\Editor.exe --Profile ABC");
        assert!(resolve_app(&apps, "Editor").is_err());
        assert_eq!(
            resolve_app(&apps, "c:\\EDITOR.exe").unwrap()["bundle_id"],
            "C:\\Editor.exe"
        );
    }

    #[tokio::test]
    async fn element_stale_triggers_one_shot_full_resync_on_next_observation() {
        let (registry, fixture, context) = setup();
        call(
            &registry,
            context.clone(),
            "get_app",
            json!({"app":"Fixture"}),
            "stale-resync",
        )
        .await;
        // Normal follow-up uses diff (`force_full: false`).
        call(
            &registry,
            context.clone(),
            "get_ax_state",
            json!({"app":"Fixture"}),
            "stale-resync",
        )
        .await;
        let last_obs = fixture
            .calls
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(name, _)| name == "get_window_state")
            .unwrap()
            .1
            .clone();
        assert_eq!(last_obs["observation_revision"]["force_full"], false);

        // Clicking an unknown/stale element ID resets `delivered_revision` so the
        // very next `get_ax_state` delivers a fresh full tree instead of `(no change)`.
        let stale = call(
            &registry,
            context.clone(),
            "click",
            json!({"app":"Fixture","element":999}),
            "stale-resync",
        )
        .await;
        assert_eq!(stale.structured_content.unwrap()["code"], "element_stale");

        call(
            &registry,
            context.clone(),
            "get_ax_state",
            json!({"app":"Fixture"}),
            "stale-resync",
        )
        .await;
        let resync_obs = fixture
            .calls
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(name, _)| name == "get_window_state")
            .unwrap()
            .1
            .clone();
        assert_eq!(resync_obs["observation_revision"]["force_full"], true);

        // Subsequent observation returns to compact diffing automatically.
        call(
            &registry,
            context,
            "get_ax_state",
            json!({"app":"Fixture"}),
            "stale-resync",
        )
        .await;
        let resumed_diff = fixture
            .calls
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(name, _)| name == "get_window_state")
            .unwrap()
            .1
            .clone();
        assert_eq!(resumed_diff["observation_revision"]["force_full"], false);
    }

    #[tokio::test]
    async fn get_state_compacts_system_daemons_and_duplicate_empty_windows() {
        let (registry, fixture, context) = setup();
        fixture.extra_apps.lock().unwrap().extend([
            json!({"name":"Finder","bundle_id":"com.apple.finder","launch_path":"/System/Library/CoreServices/Finder.app","pid":101,"running":true}),
            json!({"name":"Spotlight","bundle_id":"com.apple.Spotlight","launch_path":"/System/Library/CoreServices/Spotlight.app","pid":102,"running":true}),
            json!({"name":"talagentd","bundle_id":"com.apple.talagent","launch_path":"/System/Library/CoreServices/talagentd","pid":103,"running":true}),
            json!({"name":"Chess","bundle_id":"com.apple.Chess","launch_path":"/System/Applications/Chess.app","pid":0,"running":false}),
            json!({"name":"聚水潭","bundle_id":"com.jst.app","launch_path":"/Users/pipiwu/Applications/聚水潭.app","pid":0,"running":false}),
            json!({"name":"node","bundle_id":"","launch_path":"/opt/homebrew/bin/node","pid":104,"running":true}),
        ]);
        fixture.extra_windows.lock().unwrap().extend([
            // Duplicate empty-title windows for Fixture (which already has titled "Fixture window").
            json!({"pid":42,"window_id":10,"title":"","minimized":false,"z_index":2,"bounds":{"width":800,"height":600}}),
            json!({"pid":42,"window_id":11,"title":"","minimized":false,"z_index":3,"bounds":{"width":800,"height":600}}),
            // Empty-title Spotlight window should be dropped along with Spotlight daemon.
            json!({"pid":102,"window_id":12,"title":"","minimized":false,"z_index":4,"bounds":{"width":800,"height":600}}),
            // Titled Finder window should be kept.
            json!({"pid":101,"window_id":13,"title":"Applications","minimized":false,"z_index":5,"bounds":{"width":800,"height":600}}),
        ]);
        let res = call(&registry, context, "get_state", json!({}), "compact").await;
        assert_ne!(res.is_error, Some(true), "{}", text(&res));
        let structured = res.structured_content.unwrap();
        let app_names: Vec<&str> = structured["apps"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|a| a["displayName"].as_str())
            .collect();
        assert!(app_names.contains(&"Fixture"));
        assert!(app_names.contains(&"Finder"));
        assert!(app_names.contains(&"聚水潭"));
        assert!(!app_names.contains(&"Spotlight"));
        assert!(!app_names.contains(&"talagentd"));
        assert!(!app_names.contains(&"Chess"));
        assert!(!app_names.contains(&"node"));
        let window_titles: Vec<&str> = structured["windows"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|w| w["title"].as_str())
            .collect();
        assert_eq!(window_titles, vec!["Fixture window", "Applications"]);
    }

    #[test]
    fn resolve_app_folds_same_identity_multi_pid_but_keeps_distinct_apps_ambiguous() {
        let same_exe_apps = json!([
            {
                "name": "ChatApp",
                "bundle_id": "C:\\Program Files\\ChatApp\\chat.exe",
                "launch_path": "C:\\Program Files\\ChatApp\\chat.exe",
                "pid": 1001,
                "running": true,
                "active": false
            },
            {
                "name": "ChatApp",
                "bundle_id": "C:\\Program Files\\ChatApp\\chat.exe",
                "launch_path": "C:\\Program Files\\ChatApp\\chat.exe",
                "pid": 1002,
                "running": true,
                "active": true
            }
        ]);
        let resolved_by_name =
            resolve_app(&same_exe_apps, "ChatApp").expect("should pick active PID");
        assert_eq!(resolved_by_name["pid"], 1002);
        let resolved_by_path = resolve_app(&same_exe_apps, "C:\\Program Files\\ChatApp\\chat.exe")
            .expect("should pick active PID by path");
        assert_eq!(resolved_by_path["pid"], 1002);

        let distinct_apps = json!([
            {
                "name": "Editor",
                "bundle_id": "C:\\Apps\\EditorA\\editor.exe",
                "launch_path": "C:\\Apps\\EditorA\\editor.exe",
                "pid": 2001,
                "running": true,
                "active": false
            },
            {
                "name": "Editor",
                "bundle_id": "C:\\Apps\\EditorB\\editor.exe",
                "launch_path": "C:\\Apps\\EditorB\\editor.exe",
                "pid": 2002,
                "running": true,
                "active": true
            }
        ]);
        let err =
            resolve_app(&distinct_apps, "Editor").expect_err("distinct apps must stay ambiguous");
        assert_eq!(
            err.structured_content
                .as_ref()
                .and_then(|v| v.get("code"))
                .and_then(Value::as_str),
            Some("app_ambiguous")
        );
    }

    #[test]
    fn linux_state_filter_drops_session_daemons_but_keeps_usr_and_opt_gui_apps() {
        let titled = HashSet::new();
        for daemon in [
            "gnome-shell",
            "plasmashell",
            "xfce4-panel",
            "xfdesktop",
            "xfwm4",
            "mutter",
            "kwin_x11",
            "kwin_wayland",
            "ibus-daemon",
            "ibus-x11",
            "fcitx",
            "fcitx5",
            "xdg-desktop-portal",
            "xdg-desktop-portal-gtk",
            "at-spi-bus-launcher",
            "at-spi2-registryd",
            "gvfsd",
            "gvfsd-fuse",
            "gsd-keyboard",
            "gsd-media-keys",
            "dunst",
            "polybar",
            "plank",
            "tint2",
            "nm-applet",
            "blueman-applet",
            "qwen-cua-driver",
            "node",
        ] {
            let app = json!({
                "name": daemon,
                "bundle_id": "",
                "launch_path": format!("/usr/bin/{daemon}"),
                "pid": 500,
                "running": true
            });
            assert!(
                !should_keep_state_app(&app, &titled, false),
                "Linux daemon {daemon} without user windows should be filtered"
            );
        }

        // Legitimate Linux GUI apps installed under /usr/bin or /opt must not
        // be dropped by the macOS-only CLI path filter.
        let firefox = json!({
            "name": "Firefox",
            "bundle_id": "firefox",
            "launch_path": "/usr/bin/firefox",
            "pid": 601,
            "running": true
        });
        let chrome = json!({
            "name": "Google Chrome",
            "bundle_id": "google-chrome",
            "launch_path": "/opt/google/chrome/chrome",
            "pid": 602,
            "running": true
        });
        assert!(should_keep_state_app(&firefox, &titled, false));
        assert!(should_keep_state_app(&chrome, &titled, false));
        // On macOS the /usr/ and /opt/ running CLI filter still applies.
        assert!(!should_keep_state_app(&firefox, &titled, true));
        assert!(!should_keep_state_app(&chrome, &titled, true));

        // Even a daemon-named process is preserved if it owns a titled window.
        let titled_daemon = json!({
            "name": "gnome-shell",
            "bundle_id": "",
            "launch_path": "/usr/bin/gnome-shell",
            "pid": 700,
            "running": true
        });
        let titled_set = HashSet::from([identity(&titled_daemon)]);
        assert!(should_keep_state_app(&titled_daemon, &titled_set, false));
    }

    #[test]
    fn build_launch_app_input_passes_launch_path_and_bundle_id_on_linux() {
        let app = json!({
            "name": "Firefox",
            "bundle_id": "org.mozilla.firefox",
            "launch_path": "/usr/bin/firefox",
            "running": false
        });
        let linux_input = build_launch_app_input(&app, "Firefox", false, true);
        assert_eq!(linux_input["name"], "Firefox");
        assert_eq!(linux_input["launch_path"], "/usr/bin/firefox");
        assert_eq!(linux_input["bundle_id"], "org.mozilla.firefox");

        let no_bundle = json!({
            "name": "Text Editor",
            "bundle_id": "",
            "launch_path": "/usr/bin/gedit",
            "running": false
        });
        let linux_no_bundle = build_launch_app_input(&no_bundle, "Text Editor", false, true);
        assert_eq!(linux_no_bundle["name"], "Text Editor");
        assert_eq!(linux_no_bundle["launch_path"], "/usr/bin/gedit");
        assert!(linux_no_bundle.get("bundle_id").is_none());

        let win_input = build_launch_app_input(&app, "Firefox", true, false);
        assert_eq!(win_input["name"], "Firefox");
        assert_eq!(win_input["launch_path"], "/usr/bin/firefox");

        let mac_input = build_launch_app_input(&app, "Firefox", false, false);
        assert_eq!(mac_input, json!({"name": "/usr/bin/firefox"}));
    }

    #[test]
    fn resolve_window_by_title_binds_specific_window_across_single_process_documents() {
        let apps = json!([
            {
                "name": "soffice.bin",
                "bundle_id": "soffice.bin",
                "launch_path": "C:\\Program Files\\LibreOffice\\program\\soffice.bin",
                "pid": 4200,
                "running": true,
                "active": true
            },
            {
                "name": "Microsoft Edge",
                "bundle_id": "msedge.exe",
                "launch_path": "msedge.exe",
                "pid": 5100,
                "running": true,
                "active": false
            }
        ]);
        let windows = json!([
            {
                "pid": 4200,
                "window_id": 101,
                "title": "mesh_dfir_remediation_report.odt — LibreOffice Writer",
                "is_app_target": true,
                "is_on_screen": true,
                "minimized": false
            },
            {
                "pid": 4200,
                "window_id": 102,
                "title": "dfir_attribution_report.odt — LibreOffice Writer",
                "is_app_target": false,
                "is_on_screen": true,
                "minimized": false
            },
            {
                "pid": 5100,
                "window_id": 201,
                "title": "SOC Console - Profile 1 - Microsoft\u{200B} Edge",
                "is_app_target": true,
                "is_on_screen": true,
                "minimized": false
            },
            {
                "pid": 6300,
                "window_id": 301,
                "app_name": "pythonw.exe",
                "title": "Commit_Dialog_Modal",
                "is_app_target": true,
                "is_on_screen": true,
                "minimized": false
            }
        ]);

        let (app, pref_wid) = resolve_window_by_title(
            &apps,
            &windows,
            "dfir_attribution_report.odt - LibreOffice Writer",
        )
        .expect("should match second Writer document");
        assert_eq!(app["pid"], 4200);
        assert_eq!(pref_wid, Some(102));

        let (_, header_wid) = resolve_window_by_title(
            &apps,
            &windows,
            "soffice.bin — dfir_attribution_report.odt — LibreOffice Writer",
        )
        .expect("should match driver header string");
        assert_eq!(header_wid, Some(102));

        let (_, doc_wid) =
            resolve_window_by_title(&apps, &windows, "dfir_attribution_report.odt").unwrap();
        assert_eq!(doc_wid, Some(102));
        let (_, shared_suffix_wid) =
            resolve_window_by_title(&apps, &windows, "LibreOffice Writer").unwrap();
        assert_eq!(shared_suffix_wid, None);

        let (edge_app, edge_wid) =
            resolve_window_by_title(&apps, &windows, "SOC Console - Profile 1 - Microsoft Edge")
                .expect("should match Edge window despite U+200B");
        assert_eq!(edge_app["pid"], 5100);
        assert_eq!(edge_wid, Some(201));

        let (orphan_app, orphan_wid) =
            resolve_window_by_title(&apps, &windows, "Commit_Dialog_Modal")
                .expect("should resolve live window whose PID was omitted from list_apps");
        assert_eq!(orphan_app["pid"], 6300);
        assert_eq!(orphan_app["running"], true);
        assert_eq!(orphan_wid, Some(301));

        let mut state = AppState::default();
        let selected = state
            .select_window(4200, &windows, Some(102))
            .expect("should select preferred window 102");
        assert_eq!(selected["window_id"], 102);
        assert_eq!(state.window, Some((4200, 102)));
    }

    #[tokio::test]
    async fn multi_window_title_selectors_bind_sibling_window_and_isolate_app_state() {
        let (registry, fixture, context) = setup();
        fixture.extra_windows.lock().unwrap().push(json!({
            "pid": 42,
            "window_id": 99,
            "title": "EMEA_Tariff_Schedule.xlsx — LibreOffice Calc",
            "is_app_target": false,
            "z_index": 0,
            "bounds": {"width": 800, "height": 600}
        }));

        let sibling_obs = call(
            &registry,
            context.clone(),
            "get_app",
            json!({"app": "EMEA_Tariff_Schedule.xlsx - LibreOffice Calc"}),
            "multi-win",
        )
        .await;
        assert_ne!(sibling_obs.is_error, Some(true));
        let sibling_handle = sibling_obs.structured_content.as_ref().unwrap()["app"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(sibling_handle, "/Applications/Fixture.app#window:99");
        assert_eq!(
            sibling_obs.structured_content.as_ref().unwrap()["window"],
            "EMEA_Tariff_Schedule.xlsx — LibreOffice Calc"
        );

        let primary_obs = call(
            &registry,
            context.clone(),
            "get_app",
            json!({"app": "Fixture"}),
            "multi-win",
        )
        .await;
        assert_ne!(primary_obs.is_error, Some(true));
        assert_eq!(
            primary_obs.structured_content.as_ref().unwrap()["app"],
            "/Applications/Fixture.app"
        );
        assert_eq!(
            primary_obs.structured_content.as_ref().unwrap()["window"],
            "Fixture window"
        );

        // Both the SDK's structured `app` handle ("org.qwen.fixture#window:99") and
        // raw MCP title selectors preserve independent element IDs across windows.
        let sdk_handle_click = call(
            &registry,
            context.clone(),
            "click",
            json!({"app": sibling_handle, "element": 1}),
            "multi-win",
        )
        .await;
        assert_ne!(sdk_handle_click.is_error, Some(true));

        let title_click = call(
            &registry,
            context.clone(),
            "click",
            json!({"app": "EMEA_Tariff_Schedule.xlsx — LibreOffice Calc", "element": 1}),
            "multi-win",
        )
        .await;
        assert_ne!(title_click.is_error, Some(true));

        let primary_click = call(
            &registry,
            context.clone(),
            "click",
            json!({"app": "Fixture", "element": 1}),
            "multi-win",
        )
        .await;
        assert_ne!(primary_click.is_error, Some(true));

        // Closing the targeted sibling window fails closed instead of falling back
        // to the remaining primary window.
        fixture.extra_windows.lock().unwrap().clear();
        let closed_click = call(
            &registry,
            context,
            "click",
            json!({"app": sibling_handle, "element": 1}),
            "multi-win",
        )
        .await;
        assert_eq!(closed_click.is_error, Some(true));
        assert_eq!(
            closed_click.structured_content.as_ref().unwrap()["code"],
            "window_not_found"
        );

        let dispatched_clicks: Vec<u64> = fixture
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(tool, _)| tool == "click")
            .filter_map(|(_, args)| args["window_id"].as_u64())
            .collect();
        assert_eq!(dispatched_clicks, vec![99, 99, 7]);
    }
}
