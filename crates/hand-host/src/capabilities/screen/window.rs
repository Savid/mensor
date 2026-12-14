//! What is in front, read from `dumpsys window`.

/// What is on the screen, as the window manager tells it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Window {
    /// The title of the window with input focus, such as
    /// `com.android.settings/com.android.settings.Settings` or
    /// `NotificationShade`.
    pub focus: Option<String>,
    /// The focused app's activity, as `package/.Activity`.
    pub activity: Option<String>,
    /// The package of every window that is visible, the focused app's and
    /// the focused window's included.
    pub visible: Vec<String>,
    /// Whether the lock screen shows.
    pub locked: bool,
    /// The screen's size in pixels as it is turned now.
    pub size: (u32, u32),
}

/// The title of the window the notification shade and the lock screen are
/// drawn in.
pub(super) const SHADE: &str = "NotificationShade";

impl Window {
    /// The package of the app in front.
    pub fn package(&self) -> Option<&str> {
        let activity = self.activity.as_deref()?;
        Some(activity.split('/').next().unwrap_or(activity))
    }

    /// Whether the notification shade, or the lock screen, has focus.
    pub fn shade(&self) -> bool {
        self.focus.as_deref() == Some(SHADE)
    }
}

/// Reads the output of `dumpsys window`.
pub(super) fn parse(text: &str) -> Result<Window, String> {
    let mut window = Window::default();
    let mut size = None;
    let mut in_windows = false;
    // The package of the window block being read, and whether it is visible.
    let mut block: Option<(Option<String>, bool)> = None;
    let mut visible = Vec::new();
    let mut close = |block: &mut Option<(Option<String>, bool)>| {
        if let Some((Some(package), true)) = block.take() {
            visible.push(package);
        }
    };
    for line in text.lines() {
        let trimmed = line.trim();
        if !line.starts_with(' ') {
            close(&mut block);
            in_windows = trimmed.starts_with("WINDOW MANAGER WINDOWS");
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("mCurrentFocus=") {
            window.focus = window.focus.take().or_else(|| record_title(rest));
        } else if let Some(rest) = trimmed.strip_prefix("mFocusedApp=") {
            window.activity = window.activity.take().or_else(|| {
                record_title(rest).and_then(|t| t.split(' ').next().map(str::to_owned))
            });
        } else if trimmed == "isKeyguardShowing=true" {
            window.locked = true;
        } else if size.is_none() && trimmed.starts_with("init=") {
            size = trimmed
                .split(' ')
                .find_map(|word| word.strip_prefix("cur="))
                .and_then(dimensions);
        } else if in_windows && trimmed.starts_with("Window #") {
            close(&mut block);
            block = Some((None, false));
        } else if let Some((package, shown)) = block.as_mut().filter(|_| in_windows) {
            if let Some(name) = trimmed
                .split(' ')
                .find_map(|word| word.strip_prefix("package="))
            {
                *package = Some(name.to_owned());
            }
            if trimmed == "isVisible=true" {
                *shown = true;
            }
        }
    }
    close(&mut block);
    window.size = size.ok_or("dumpsys window did not say the screen's size")?;
    let focused = [window.focus.as_deref(), window.activity.as_deref()]
        .into_iter()
        .flatten()
        .filter_map(|title| title.split_once('/').map(|(package, _)| package.to_owned()));
    for package in focused.chain(visible) {
        if !window.visible.contains(&package) {
            window.visible.push(package);
        }
    }
    Ok(window)
}

/// The title inside `Window{e54ab25 u0 Title}` or
/// `ActivityRecord{67853618 u0 package/.Activity t37}`; `None` for `null`.
fn record_title(record: &str) -> Option<String> {
    let inside = record.split_once('{')?.1.strip_suffix('}')?;
    let mut words = inside.splitn(3, ' ');
    words.next();
    words.next();
    words.next().map(str::to_owned)
}

fn dimensions(text: &str) -> Option<(u32, u32)> {
    let (width, height) = text.split_once('x')?;
    Some((width.parse().ok()?, height.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The parts of a real `dumpsys window` this reads, cut down, with the
    /// Settings app in front of a launcher and the status bar.
    const SETTINGS: &str = "\
WINDOW MANAGER POLICY STATE (dumpsys window policy)
    mKeyguardOccluded=false
    isKeyguardShowing=false
WINDOW MANAGER DISPLAY CONTENTS (dumpsys window displays)
  Display: mDisplayId=0 (organized)
    init=1440x3040 560dpi mMinSizeOfResizeableTaskDp=220 cur=1440x3040 app=1440x3040 rng=1440x1440-3040x3040
  mCurrentFocus=Window{a1 u0 com.android.settings/com.android.settings.Settings}
  mFocusedApp=ActivityRecord{b2 u0 com.android.settings/.Settings t40}
WINDOW MANAGER WINDOWS (dumpsys window windows)
  Window #0 Window{c3 u0 StatusBar}:
    mOwnerUid=10136 showForAllUsers=true package=com.android.systemui appop=NONE
    isOnScreen=true
    isVisible=true
  Window #1 Window{d4 u0 PopupWindow:9f}:
    mOwnerUid=10200 showForAllUsers=false package=org.example.overlay appop=NONE
    isVisible=true
  Window #2 Window{e5 u0 com.android.launcher3/com.android.launcher3.Launcher}:
    mOwnerUid=10100 showForAllUsers=false package=com.android.launcher3 appop=NONE
    isOnScreen=false
    isVisible=false
WINDOW MANAGER TRACE (dumpsys window trace)
";

    #[test]
    fn the_focused_app_and_every_visible_window_are_read() {
        let window = parse(SETTINGS).unwrap();
        assert_eq!(
            window.focus.as_deref(),
            Some("com.android.settings/com.android.settings.Settings")
        );
        assert_eq!(
            window.activity.as_deref(),
            Some("com.android.settings/.Settings")
        );
        assert_eq!(window.package(), Some("com.android.settings"));
        assert_eq!(window.size, (1440, 3040));
        assert!(!window.locked);
        assert!(!window.shade());
        // A popup's title names no package; its block does.
        assert_eq!(
            window.visible,
            [
                "com.android.settings",
                "com.android.systemui",
                "org.example.overlay"
            ]
        );
    }

    #[test]
    fn the_lock_screen_is_the_shade_in_focus() {
        let locked = SETTINGS
            .replace("isKeyguardShowing=false", "isKeyguardShowing=true")
            .replace(
                "mCurrentFocus=Window{a1 u0 com.android.settings/com.android.settings.Settings}",
                "mCurrentFocus=Window{f6 u0 NotificationShade}",
            )
            .replace("cur=1440x3040", "cur=3040x1440");
        let window = parse(&locked).unwrap();
        assert!(window.locked);
        assert!(window.shade());
        assert_eq!(window.size, (3040, 1440));
    }

    #[test]
    fn no_focus_and_no_size_are_told_apart() {
        let none = SETTINGS.replace(
            "mCurrentFocus=Window{a1 u0 com.android.settings/com.android.settings.Settings}",
            "mCurrentFocus=null",
        );
        assert_eq!(parse(&none).unwrap().focus, None);
        assert!(parse("WINDOW MANAGER WINDOWS\n").is_err());
    }
}
