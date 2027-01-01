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
    pub(crate) state: String,
}

// Runtime

#[derive(Serialize)]
pub(crate) struct RunIfWaitingForDebugger {}
method!("Runtime.runIfWaitingForDebugger", RunIfWaitingForDebugger => Empty);

/// Stops the script running in a target, such as an `eval` that ran out of time.
#[derive(Serialize)]
pub(crate) struct TerminateExecution {}
method!("Runtime.terminateExecution", TerminateExecution => Empty);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Evaluate<'a> {
    pub(crate) expression: &'a str,
    pub(crate) return_by_value: bool,
    pub(crate) await_promise: bool,
    pub(crate) user_gesture: bool,
    /// The world to run in: the page's own unless given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) context_id: Option<i64>,
    /// What the browser is to let go of the answer with, if that is an object.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) object_group: Option<&'static str>,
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
    #[serde(rename = "objectId")]
    pub(crate) object_id: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CallFunctionOn<'a> {
    pub(crate) function_declaration: &'a str,
    pub(crate) object_id: &'a str,
    pub(crate) arguments: [CallArgument<'a>; 1],
    pub(crate) return_by_value: bool,
    pub(crate) user_gesture: bool,
}
method!("Runtime.callFunctionOn", CallFunctionOn<'_> => Evaluated);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum CallArgument<'a> {
    Value(&'a str),
    ObjectId(&'a str),
}

#[derive(Deserialize)]
pub(crate) struct ExceptionDetails {
    text: String,
    exception: Option<RemoteObject>,
}

impl ExceptionDetails {
    /// What was thrown, in words.
    pub(crate) fn said(self) -> String {
        let thrown = self.exception.and_then(|thrown| {
            let value = |value: Value| value.to_string();
            thrown.description.or_else(|| thrown.value.map(value))
        });
        format!("{} {}", self.text, thrown.unwrap_or_default())
            .trim()
            .to_owned()
    }
}

// Security

/// Answered with a [`VisibleSecurityState`] for the page there is, too.
#[derive(Serialize)]
pub(crate) struct EnableSecurity {}
method!("Security.enable", EnableSecurity => Empty);

#[derive(Serialize)]
pub(crate) struct DisableSecurity {}
method!("Security.disable", DisableSecurity => Empty);

/// `Security.visibleSecurityStateChanged`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VisibleSecurityState {
    visible_security_state: SecurityState,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SecurityState {
    security_state: String,
    certificate_security_state: Option<CertificateState>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CertificateState {
    certificate_network_error: Option<String>,
}

impl VisibleSecurityState {
    /// Encrypted, by a certificate the browser holds for valid.
    pub(crate) fn is_secure(&self) -> bool {
        let state = &self.visible_security_state;
        let certificate = state.certificate_security_state.as_ref();
        state.security_state == "secure"
            && certificate.is_some_and(|state| state.certificate_network_error.is_none())
    }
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

/// A world of a frame's document that shares its nodes and none of its scripts' names: the same one for the same name.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateIsolatedWorld<'a> {
    pub(crate) frame_id: &'a str,
    pub(crate) world_name: &'static str,
}
method!("Page.createIsolatedWorld", CreateIsolatedWorld<'_> => World);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct World {
    pub(crate) execution_context_id: i64,
}

/// The frames of a session's own process.
#[derive(Serialize)]
pub(crate) struct GetFrameTree {}
method!("Page.getFrameTree", GetFrameTree => Frames);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Frames {
    pub(crate) frame_tree: FrameTree,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FrameTree {
    frame: Frame,
    #[serde(default)]
    child_frames: Vec<FrameTree>,
}

impl FrameTree {
    /// The ids of the frames in this one.
    pub(crate) fn inner(self) -> Vec<String> {
        let mut found = Vec::new();
        let mut trees = self.child_frames;
        while let Some(tree) = trees.pop() {
            found.push(tree.frame.id);
            trees.extend(tree.child_frames);
        }
        found
    }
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

/// Has a page that asks for a file tell of it: a browser with no window has nowhere to ask.
#[derive(Serialize)]
pub(crate) struct SetInterceptFileChooserDialog {
    pub(crate) enabled: bool,
}
method!("Page.setInterceptFileChooserDialog", SetInterceptFileChooserDialog => Empty);

/// `Page.fileChooserOpened`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FileChooserOpened {
    /// The input that asks: none when a script does without one.
    pub(crate) backend_node_id: Option<i64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SetFileInputFiles<'a> {
    pub(crate) files: &'a [&'a str],
    pub(crate) backend_node_id: i64,
}
method!("DOM.setFileInputFiles", SetFileInputFiles<'_> => Empty);

// Network

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EnableNetwork {
    /// How much of the answers the browser keeps for whoever asks for them.
    pub(crate) max_total_buffer_size: u64,
}
method!("Network.enable", EnableNetwork => Empty);

#[derive(Serialize)]
pub(crate) struct DisableNetwork {}
method!("Network.disable", DisableNetwork => Empty);

/// `Network.requestWillBeSent`, `Network.loadingFinished`, `Network.loadingFailed`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RequestEvent {
    pub(crate) request_id: String,
    /// What it is for: `Fetch`, `Script`, `Image`.
    #[serde(rename = "type", default)]
    pub(crate) kind: String,
}

// Accessibility

/// The tree of the document in `frame_id`, a frame of the session's own process, or else of the session's.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GetFullAxTree<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) frame_id: Option<&'a str>,
}
method!("Accessibility.getFullAXTree", GetFullAxTree<'_> => AxTree);

#[derive(Deserialize)]
pub(crate) struct AxTree {
    pub(crate) nodes: Vec<AxNode>,
}

/// Every document of a session's process as it is laid out, with the pointer's shape over each node.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CaptureSnapshot {
    pub(crate) computed_styles: [&'static str; 1],
}
method!("DOMSnapshot.captureSnapshot", CaptureSnapshot => Captured);

/// Nodes are named by their place in their document's lists, and strings by theirs in `strings`.
#[derive(Deserialize)]
pub(crate) struct Captured {
    pub(crate) documents: Vec<LaidOut>,
    pub(crate) strings: Vec<String>,
}

#[derive(Deserialize)]
pub(crate) struct LaidOut {
    pub(crate) nodes: NodeTree,
    pub(crate) layout: LayoutTree,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NodeTree {
    /// -1 for the document.
    pub(crate) parent_index: Vec<i64>,
    pub(crate) node_type: Vec<u8>,
    pub(crate) backend_node_id: Vec<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LayoutTree {
    pub(crate) node_index: Vec<usize>,
    /// The styles asked for: none for a text.
    pub(crate) styles: Vec<Vec<usize>>,
}

impl Captured {
    /// The elements the pointer becomes a hand over, but for those that only take it from the one they are in.
    pub(crate) fn clickable(&self) -> Vec<i64> {
        let mut found = Vec::new();
        for LaidOut { nodes, layout } in &self.documents {
            let mut hand = vec![None; nodes.backend_node_id.len()];
            for (&node, styles) in layout.node_index.iter().zip(&layout.styles) {
                let cursor = styles.first().and_then(|&style| self.strings.get(style));
                if let (Some(hand), Some(cursor)) = (hand.get_mut(node), cursor) {
                    *hand = Some(cursor == "pointer");
                }
            }
            // A parent comes before its children. One that is not laid out, such as a shadow root, is as its own.
            for node in 0..hand.len() {
                let parent = nodes.parent_index.get(node).copied();
                let parent = parent.and_then(|parent| *hand.get(usize::try_from(parent).ok()?)?);
                if hand[node] == Some(true)
                    && parent != Some(true)
                    && nodes.node_type.get(node) == Some(&1)
                {
                    found.push(nodes.backend_node_id[node]);
                }
                hand[node] = hand[node].or(parent);
            }
        }
        found
    }
}

// DOM

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ResolveNode {
    pub(crate) backend_node_id: i64,
    pub(crate) execution_context_id: i64,
    pub(crate) object_group: &'static str,
}
method!("DOM.resolveNode", ResolveNode => Resolved);

/// Lets go of what scripts were given: until then the browser keeps it, off the page or not.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReleaseObjectGroup {
    pub(crate) object_group: &'static str,
}
method!("Runtime.releaseObjectGroup", ReleaseObjectGroup => Empty);

#[derive(Deserialize)]
pub(crate) struct Resolved {
    pub(crate) object: RemoteObject,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DescribeNode {
    pub(crate) backend_node_id: i64,
}
method!("DOM.describeNode", DescribeNode => Described);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DescribeObject<'a> {
    pub(crate) object_id: &'a str,
}
method!("DOM.describeNode", DescribeObject<'_> => Described);

#[derive(Deserialize)]
pub(crate) struct Described {
    pub(crate) node: DescribedNode,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DescribedNode {
    /// The frame a frame element shows, if any.
    pub(crate) frame_id: Option<String>,
    /// Closed ones too.
    #[serde(default)]
    pub(crate) shadow_roots: Vec<ShadowRoot>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ShadowRoot {
    pub(crate) shadow_root_type: String,
    pub(crate) backend_node_id: i64,
}

/// What is at a place in a session's document. A place out of view has nothing.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GetNodeForLocation {
    pub(crate) x: i64,
    pub(crate) y: i64,
    /// Finds what the pointer goes through too.
    pub(crate) ignore_pointer_events_none: bool,
}
method!("DOM.getNodeForLocation", GetNodeForLocation => Located);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Located {
    pub(crate) backend_node_id: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GetBoxModel {
    pub(crate) backend_node_id: i64,
}
method!("DOM.getBoxModel", GetBoxModel => Boxed);

#[derive(Deserialize)]
pub(crate) struct Boxed {
    pub(crate) model: BoxModel,
}

/// Four corners each, clockwise from the top left of the element.
#[derive(Deserialize)]
pub(crate) struct BoxModel {
    pub(crate) content: [f64; 8],
    pub(crate) border: [f64; 8],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ScrollIntoViewIfNeeded {
    pub(crate) backend_node_id: i64,
    /// The part of it to show, from its top left corner: all of it unless given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) rect: Option<Area>,
}
method!("DOM.scrollIntoViewIfNeeded", ScrollIntoViewIfNeeded => Empty);

#[derive(Clone, Copy, Serialize)]
pub(crate) struct Area {
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) width: f64,
    pub(crate) height: f64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GetContentQuads {
    pub(crate) backend_node_id: i64,
}
method!("DOM.getContentQuads", GetContentQuads => Quads);

#[derive(Deserialize)]
pub(crate) struct Quads {
    pub(crate) quads: Vec<[f64; 8]>,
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
    #[serde(rename = "defaultPrompt", default)]
    pub(crate) default_prompt: String,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_page_is_secure_only_with_a_certificate_the_browser_takes() {
        // As Chrome 150 tells of a page with a good certificate, one whose certificate it was told to pass over, and
        // one over HTTP; what is made of the first two is not.
        let good = json!({"protocol": "TLS 1.3", "subjectName": "example.org"});
        let bad = json!({"protocol": "TLS 1.3", "subjectName": "localhost",
            "certificateNetworkError": "net::ERR_CERT_AUTHORITY_INVALID"});
        let issues = json!([]);
        for (state, secure) in [
            (
                json!({"securityState": "secure", "certificateSecurityState": good, "securityStateIssueIds": issues}),
                true,
            ),
            (
                json!({"securityState": "insecure-broken", "certificateSecurityState": bad, "securityStateIssueIds": issues}),
                false,
            ),
            (
                json!({"securityState": "neutral", "securityStateIssueIds": ["scheme-is-not-cryptographic"]}),
                false,
            ),
            (
                json!({"securityState": "secure", "certificateSecurityState": bad, "securityStateIssueIds": issues}),
                false,
            ),
            (
                json!({"securityState": "secure", "securityStateIssueIds": issues}),
                false,
            ),
        ] {
            let told = json!({"visibleSecurityState": state});
            let read = VisibleSecurityState::deserialize(&told).unwrap();
            assert_eq!(read.is_secure(), secure, "{told}");
        }
    }
}
