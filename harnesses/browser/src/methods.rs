//! The CDP methods the harness uses, and their answers: these
//! and no others.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cdp::Method;
use crate::snapshot::AxNode;

macro_rules! method {
    ($name:literal, $request:ty => $response:ty) => {
        impl Method for $request {
            const NAME: &'static str = $name;
            type Response = $response;
        }
    };
}

/// An answer whose content is not used.
#[derive(Debug, Deserialize)]
pub(crate) struct Empty {}

// Target

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SetAutoAttach {
    pub(crate) auto_attach: bool,
    pub(crate) wait_for_debugger_on_start: bool,
    pub(crate) flatten: bool,
}
method!("Target.setAutoAttach", SetAutoAttach => Empty);

#[derive(Serialize)]
pub(crate) struct CreateTarget<'a> {
    pub(crate) url: &'a str,
}
method!("Target.createTarget", CreateTarget<'_> => Created);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Created {
    pub(crate) target_id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CloseTarget<'a> {
    pub(crate) target_id: &'a str,
}
method!("Target.closeTarget", CloseTarget<'_> => Empty);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ActivateTarget<'a> {
    pub(crate) target_id: &'a str,
}
method!("Target.activateTarget", ActivateTarget<'_> => Empty);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GetTargetInfo<'a> {
    pub(crate) target_id: &'a str,
}
method!("Target.getTargetInfo", GetTargetInfo<'_> => TargetInfoAnswer);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TargetInfoAnswer {
    pub(crate) target_info: TargetInfo,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TargetInfo {
    pub(crate) target_id: String,
    #[serde(rename = "type")]
    pub(crate) kind: String,
    #[serde(default)]
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) url: String,
}

/// `Target.attachedToTarget`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AttachedToTarget {
    pub(crate) session_id: String,
    pub(crate) target_info: TargetInfo,
    #[serde(default)]
    pub(crate) waiting_for_debugger: bool,
}

/// `Target.detachedFromTarget`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DetachedFromTarget {
    pub(crate) session_id: String,
}

// Browser

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SetDownloadBehavior<'a> {
    pub(crate) behavior: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) download_path: Option<&'a str>,
    pub(crate) events_enabled: bool,
}
method!("Browser.setDownloadBehavior", SetDownloadBehavior<'_> => Empty);

#[derive(Serialize)]
pub(crate) struct CancelDownload<'a> {
    pub(crate) guid: &'a str,
}
method!("Browser.cancelDownload", CancelDownload<'_> => Empty);

/// `Browser.downloadWillBegin`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DownloadWillBegin {
    pub(crate) guid: String,
    #[serde(default)]
    pub(crate) suggested_filename: String,
}

/// `Browser.downloadProgress`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DownloadProgress {
    pub(crate) guid: String,
    #[serde(default)]
    pub(crate) received_bytes: f64,
    pub(crate) state: String,
}

// Runtime

#[derive(Serialize)]
pub(crate) struct RunIfWaitingForDebugger {}
method!("Runtime.runIfWaitingForDebugger", RunIfWaitingForDebugger => Empty);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Evaluate<'a> {
    pub(crate) expression: &'a str,
    pub(crate) return_by_value: bool,
    pub(crate) await_promise: bool,
    pub(crate) user_gesture: bool,
}
method!("Runtime.evaluate", Evaluate<'_> => Evaluated);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Evaluated {
    pub(crate) result: RemoteObject,
    pub(crate) exception_details: Option<ExceptionDetails>,
}

#[derive(Deserialize)]
pub(crate) struct RemoteObject {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    pub(crate) value: Option<Value>,
    pub(crate) description: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct ExceptionDetails {
    pub(crate) text: String,
    pub(crate) exception: Option<RemoteObject>,
}

// Page

#[derive(Serialize)]
pub(crate) struct Enable {}
method!("Page.enable", Enable => Empty);

#[derive(Serialize)]
pub(crate) struct Navigate<'a> {
    pub(crate) url: &'a str,
}
method!("Page.navigate", Navigate<'_> => Navigated);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Navigated {
    /// None for a navigation within the same document.
    pub(crate) loader_id: Option<String>,
    pub(crate) error_text: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct GetNavigationHistory {}
method!("Page.getNavigationHistory", GetNavigationHistory => History);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct History {
    pub(crate) current_index: usize,
    pub(crate) entries: Vec<HistoryEntry>,
}

#[derive(Deserialize)]
pub(crate) struct HistoryEntry {
    pub(crate) id: i64,
    pub(crate) url: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NavigateToHistoryEntry {
    pub(crate) entry_id: i64,
}
method!("Page.navigateToHistoryEntry", NavigateToHistoryEntry => Empty);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CaptureScreenshot {
    pub(crate) format: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) quality: Option<u8>,
    pub(crate) clip: Clip,
    pub(crate) capture_beyond_viewport: bool,
}
method!("Page.captureScreenshot", CaptureScreenshot => Screenshot);

#[derive(Clone, Copy, Debug, Serialize)]
pub(crate) struct Clip {
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) width: f64,
    pub(crate) height: f64,
    pub(crate) scale: f64,
}

#[derive(Deserialize)]
pub(crate) struct Screenshot {
    pub(crate) data: String,
}

#[derive(Serialize)]
pub(crate) struct GetLayoutMetrics {}
method!("Page.getLayoutMetrics", GetLayoutMetrics => LayoutMetrics);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LayoutMetrics {
    pub(crate) css_visual_viewport: VisualViewport,
    pub(crate) css_content_size: Rect,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VisualViewport {
    pub(crate) page_x: f64,
    pub(crate) page_y: f64,
    pub(crate) client_width: f64,
    pub(crate) client_height: f64,
}

#[derive(Deserialize)]
pub(crate) struct Rect {
    pub(crate) width: f64,
    pub(crate) height: f64,
}

/// `Page.frameRequestedNavigation`, `Page.frameStartedLoading`,
/// `Page.frameStoppedLoading`, `Page.navigatedWithinDocument`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FrameEvent {
    pub(crate) frame_id: String,
}

/// `Page.frameNavigated`.
#[derive(Deserialize)]
pub(crate) struct FrameNavigated {
    pub(crate) frame: Frame,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Frame {
    pub(crate) id: String,
    /// The document's loader: a new one for each new document.
    #[serde(default)]
    pub(crate) loader_id: String,
}

// Accessibility

#[derive(Serialize)]
pub(crate) struct GetFullAxTree {}
method!("Accessibility.getFullAXTree", GetFullAxTree => AxTree);

#[derive(Deserialize)]
pub(crate) struct AxTree {
    pub(crate) nodes: Vec<AxNode>,
}

// DOM

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ScrollIntoViewIfNeeded {
    pub(crate) backend_node_id: i64,
}
method!("DOM.scrollIntoViewIfNeeded", ScrollIntoViewIfNeeded => Empty);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GetContentQuads {
    pub(crate) backend_node_id: i64,
}
method!("DOM.getContentQuads", GetContentQuads => Quads);

#[derive(Deserialize)]
pub(crate) struct Quads {
    pub(crate) quads: Vec<Vec<f64>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Focus {
    pub(crate) backend_node_id: i64,
}
method!("DOM.focus", Focus => Empty);

// Input

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DispatchMouseEvent {
    #[serde(rename = "type")]
    pub(crate) kind: &'static str,
    pub(crate) x: f64,
    pub(crate) y: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) button: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) click_count: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) delta_x: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) delta_y: Option<f64>,
}
method!("Input.dispatchMouseEvent", DispatchMouseEvent => Empty);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DispatchKeyEvent<'a> {
    #[serde(rename = "type")]
    pub(crate) kind: &'static str,
    pub(crate) modifiers: u8,
    pub(crate) key: &'a str,
    pub(crate) code: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) text: Option<&'a str>,
    pub(crate) windows_virtual_key_code: u32,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    pub(crate) commands: &'a [&'a str],
}
method!("Input.dispatchKeyEvent", DispatchKeyEvent<'_> => Empty);

#[derive(Serialize)]
pub(crate) struct InsertText<'a> {
    pub(crate) text: &'a str,
}
method!("Input.insertText", InsertText<'_> => Empty);

// Fetch

#[derive(Serialize)]
pub(crate) struct FetchEnable {
    pub(crate) patterns: [RequestPattern; 1],
}
method!("Fetch.enable", FetchEnable => Empty);

/// Requests to hold: every one, of every kind, unless `resource_type`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RequestPattern {
    pub(crate) url_pattern: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) resource_type: Option<&'static str>,
    pub(crate) request_stage: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContinueRequest<'a> {
    pub(crate) request_id: &'a str,
}
method!("Fetch.continueRequest", ContinueRequest<'_> => Empty);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FailRequest<'a> {
    pub(crate) request_id: &'a str,
    pub(crate) error_reason: &'static str,
}
method!("Fetch.failRequest", FailRequest<'_> => Empty);

/// `Fetch.requestPaused`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RequestPaused {
    pub(crate) request_id: String,
    pub(crate) request: PausedRequest,
    #[serde(default)]
    pub(crate) resource_type: String,
}

#[derive(Deserialize)]
pub(crate) struct PausedRequest {
    pub(crate) url: String,
}

#[derive(Serialize)]
pub(crate) struct BrowserClose {}
method!("Browser.close", BrowserClose => Empty);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HandleJavaScriptDialog<'a> {
    pub(crate) accept: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) prompt_text: Option<&'a str>,
}
method!("Page.handleJavaScriptDialog", HandleJavaScriptDialog<'_> => Empty);

/// `Page.javascriptDialogOpening`.
#[derive(Deserialize)]
pub(crate) struct DialogOpening {
    #[serde(default)]
    pub(crate) message: String,
    #[serde(rename = "type", default)]
    pub(crate) kind: String,
}
