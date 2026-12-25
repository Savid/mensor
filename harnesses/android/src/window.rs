//! What is in front, read from `dumpsys window -a`. A window's title is the app's to choose and may hold newlines, so
//! anything that could be a forged line makes the list of windows unreadable, for the guard to refuse.

/// What is on the screen, as the window manager tells it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Window {
    /// The title of the window with input focus, such as
    /// `com.android.settings/com.android.settings.Settings` or
    /// `NotificationShade`.
    pub focus: Option<String>,
    /// The package that owns the window with input focus.
    pub focus_package: Option<String>,
    /// The focused app's activity, as `package/.Activity`.
    pub activity: Option<String>,
    /// The task the focused app's activity is in.
    pub task: Option<u32>,
    /// The package of every window that is visible, the focused app's and
    /// the focused window's included.
    pub visible: Vec<String>,
    /// Every visible window: who owns it, and its title.
    pub surfaces: Vec<Surface>,
    /// Why the list of windows cannot be trusted, if it cannot: a window
    /// whose owner was not read, a title that runs over lines, or no
    /// windows at all.
    pub unreadable: Option<String>,
    /// Whether the lock screen shows.
    pub locked: bool,
    /// The screen's size in pixels as it is turned now.
    pub size: (u32, u32),
    /// The top of a visible navigation bar spanning the bottom of the main display.
    pub navigation_top: Option<u32>,
}

/// One visible window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Surface {
    /// The package that owns it.
    pub package: String,
    /// Its title.
    pub title: String,
}

/// The title of the window the notification shade and the lock screen are
/// drawn in.
pub const SHADE: &str = "NotificationShade";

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

    /// Every package in front: the focused app's, the focused window's and
    /// every visible window's.
    pub fn packages(&self) -> impl Iterator<Item = &str> {
        self.package()
            .into_iter()
            .chain(self.focus_package.as_deref())
            .chain(self.visible.iter().map(String::as_str))
    }
}

/// One `Window #` block, as it is read.
#[derive(Default)]
struct Block {
    number: Option<usize>,
    hash: String,
    title: String,
    package: Option<String>,
    visible: Option<bool>,
    /// The title did not end on its own line.
    broken: bool,
}

/// Reads the output of `dumpsys window -a`. It fails only when the
/// screen's size is missing: a list of windows that cannot be trusted is
/// said in [`Window::unreadable`], for whoever relies on it to refuse.
pub fn parse(text: &str) -> Result<Window, String> {
    let mut window = Window::default();
    let mut size = None;
    let mut in_windows = false;
    // Focus, app, size and lock screen are said once for each display; the phone's own is display 0.
    let mut main = true;
    let mut block: Option<Block> = None;
    let mut blocks: Vec<Block> = Vec::new();
    // The line that ended the list of windows: no window may follow, nor that line again, as it does when a title,
    // which Android writes twice, forged it.
    let mut ended: Option<&str> = None;
    let mut focus_hash: Option<String> = None;
    let mut headers: Vec<&str> = Vec::new();
    let (mut focuses, mut apps, mut keyguards) = (0, 0, 0);
    // A window's title is the app's to choose, and can hold newlines: what
    // follows one can look like anything here. Whatever it forges shows as
    // a line out of place, or a line said twice that is said once.
    let mut forged: Option<String> = None;
    // The last ANR comes first, and until Android 15 holds the windows and displays as they were then.
    let now = text.find("WINDOW MANAGER POLICY STATE").unwrap_or(0);
    for line in text[now..].lines() {
        let trimmed = line.trim();
        if line.starts_with("WINDOW MANAGER ") {
            if headers.contains(&line) {
                forged = Some(format!("the section {line} is there twice"));
            }
            headers.push(line);
            blocks.extend(block.take());
            in_windows = line.starts_with("WINDOW MANAGER WINDOWS");
            continue;
        }
        if in_windows {
            if ended == Some(line) {
                forged = Some("the list of windows ends twice".into());
            }
            if let Some(header) = line.strip_prefix("  Window #") {
                blocks.extend(block.take());
                let opened = header_block(header);
                if ended.is_some() || opened.number != Some(blocks.len()) {
                    forged = Some(format!("window {} is out of place", opened.hash));
                }
                block = Some(opened);
                continue;
            }
            // The rule that ends the list is the one line at the margin.
            let rule = !line.is_empty() && line.bytes().all(|byte| byte == b'-');
            if rule {
                blocks.extend(block.take());
                ended.get_or_insert(line);
                continue;
            }
            // Past the list, Android writes the state of accessibility services there.
            if ended.is_none() && !line.starts_with(' ') && !line.is_empty() {
                forged = Some("a line in the list of windows is at the margin".into());
                if let Some(open) = block.as_mut() {
                    open.broken = true;
                }
                continue;
            }
            if let Some(open) = block.as_mut() {
                if line.starts_with("    ") {
                    if let Some(rest) = trimmed.strip_prefix("mOwnerUid=") {
                        // A window has one owner. Its title, which Android writes above this line and again below
                        // it, forged the other.
                        open.broken |= open.package.is_some();
                        open.package = rest
                            .split(' ')
                            .find_map(|word| word.strip_prefix("package="))
                            .map(str::to_owned);
                    } else if let Some(shown) = trimmed.strip_prefix("isVisible=") {
                        // Shown if any line says so.
                        open.visible = Some(open.visible == Some(true) || shown == "true");
                    }
                    continue;
                }
                if !line.is_empty() {
                    blocks.extend(block.take());
                    ended.get_or_insert(line);
                }
            }
            continue;
        }
        if let Some(display) = trimmed.strip_prefix("Display: mDisplayId=") {
            main = display.split(' ').next() == Some("0");
        } else if !main {
        } else if let Some(showing) = trimmed.strip_prefix("isKeyguardShowing=") {
            keyguards += 1;
            window.locked |= showing == "true";
        } else if let Some(rest) = trimmed.strip_prefix("mCurrentFocus=") {
            focuses += 1;
            window.focus = record_title(rest);
            focus_hash = record_hash(rest);
        } else if let Some(rest) = trimmed.strip_prefix("mFocusedApp=") {
            apps += 1;
            let title = record_title(rest);
            let mut words = title.as_deref().unwrap_or_default().split(' ');
            window.activity = words.next().filter(|w| !w.is_empty()).map(str::to_owned);
            window.task = words.find_map(|word| word.strip_prefix('t')?.parse().ok());
        } else if size.is_none() && trimmed.starts_with("init=") {
            size = trimmed
                .split(' ')
                .find_map(|word| word.strip_prefix("cur="))
                .and_then(dimensions);
        }
    }
    blocks.extend(block.take());
    window.size = size.ok_or("dumpsys window did not say the screen's size")?;
    window.navigation_top = navigation_top(&text[now..], window.size);
    if focuses > 1 || apps > 1 || keyguards > 1 {
        forged = Some("what has focus is said more than once".into());
    }
    add_windows(&mut window, &blocks, focus_hash.as_deref(), forged);
    Ok(window)
}

/// Adds what `blocks` say is on the screen to `window`, and why they cannot be trusted, `forged` for one.
fn add_windows(
    window: &mut Window,
    blocks: &[Block],
    focus_hash: Option<&str>,
    forged: Option<String>,
) {
    if blocks.is_empty() {
        window.unreadable = Some("dumpsys window listed no windows".into());
    }
    for block in blocks {
        if block.broken {
            window.unreadable = Some(format!(
                "a window's title forges lines ({}), so whose windows are on the screen cannot be told",
                block.hash
            ));
        }
        let Some(package) = &block.package else {
            window.unreadable = Some(format!(
                "the owner of window {} could not be read",
                block.hash
            ));
            continue;
        };
        if focus_hash == Some(block.hash.as_str()) {
            window.focus_package = Some(package.clone());
        }
        // A window that does not say it is hidden counts as shown.
        if block.visible.unwrap_or(true) {
            window.surfaces.push(Surface {
                package: package.clone(),
                title: block.title.clone(),
            });
        }
    }
    if let Some(forged) = forged {
        window.unreadable = Some(format!(
            "{forged}: a window's title may be made to look like more of the list, so whose windows are on \
             the screen cannot be told"
        ));
    }
    let in_front = [window.focus.as_deref(), window.activity.as_deref()]
        .into_iter()
        .flatten()
        .filter_map(|title| title.split_once('/').map(|(package, _)| package.to_owned()));
    let shown = window
        .surfaces
        .iter()
        .map(|surface| surface.package.clone());
    let all: Vec<String> = in_front
        .chain(window.focus_package.clone())
        .chain(shown)
        .collect();
    for package in all {
        if !window.visible.contains(&package) {
            window.visible.push(package);
        }
    }
}

/// `0 Window{c3 u0 StatusBar}:`, after `  Window #`.
fn header_block(header: &str) -> Block {
    let (number, record) = header.split_once(' ').unwrap_or((header, ""));
    let whole = record.ends_with("}:");
    let record = record.strip_suffix(':').unwrap_or(record);
    Block {
        number: number.parse().ok(),
        hash: record_hash(record).unwrap_or_default(),
        title: record_title(record).unwrap_or_default(),
        broken: !whole,
        ..Block::default()
    }
}

/// The title inside `Window{e54ab25 u0 Title}` or
/// `ActivityRecord{67853618 u0 package/.Activity t37}`; `None` for `null`.
fn record_title(record: &str) -> Option<String> {
    let inside = record.split_once('{')?.1;
    let inside = inside.strip_suffix('}').unwrap_or(inside);
    let mut words = inside.splitn(3, ' ');
    words.next();
    words.next();
    words.next().map(str::to_owned)
}

/// The hash inside `Window{e54ab25 u0 Title}`.
fn record_hash(record: &str) -> Option<String> {
    let inside = record.split_once('{')?.1;
    inside.split(' ').next().map(str::to_owned)
}

/// The main display's navigation inset, from its own window manager section.
fn navigation_top(text: &str, size: (u32, u32)) -> Option<u32> {
    let (_, displays) = text.split_once("\nWINDOW MANAGER DISPLAY CONTENTS")?;
    displays
        .lines()
        .take_while(|line| !line.starts_with("WINDOW MANAGER "))
        .skip_while(|line| !line.starts_with("  Display: mDisplayId=0 "))
        .skip(1)
        .take_while(|line| !line.starts_with("  Display: mDisplayId="))
        .filter_map(|line| bottom_inset(line, size))
        .min()
}

/// The visible, full-width bottom inset from the display's `InsetsState`. Side bars and floating
/// insets cannot tell where a page ends.
fn bottom_inset(line: &str, (width, height): (u32, u32)) -> Option<u32> {
    let mut fields = line
        .strip_prefix("        InsetsSource id=")?
        .split_whitespace();
    fields.next()?;
    if fields.next()? != "type=navigationBars" {
        return None;
    }
    let frame = fields
        .next()?
        .strip_prefix("frame=[0,")?
        .strip_suffix(']')?;
    let (top, end) = frame.split_once("][")?;
    let (right, bottom) = end.split_once(',')?;
    let top: u32 = top.parse().ok()?;
    (top > 0
        && top < height
        && right.parse::<u32>().ok()? == width
        && bottom.parse::<u32>().ok()? == height
        && fields.any(|field| field == "visible=true"))
    .then_some(top)
}

fn dimensions(text: &str) -> Option<(u32, u32)> {
    let (width, height) = text.split_once('x')?;
    Some((width.parse().ok()?, height.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The parts of a real `dumpsys window -a` this reads, cut down, with
    /// the Settings app in front of a launcher and the status bar.
    const SETTINGS: &str = "\
WINDOW MANAGER POLICY STATE (dumpsys window policy)
    mKeyguardOccluded=false
WINDOW MANAGER DISPLAY CONTENTS (dumpsys window displays)
  Display: mDisplayId=0 (organized)
    init=1440x3040 560dpi mMinSizeOfResizeableTaskDp=220 cur=1440x3040 app=1440x3040 rng=1440x1440-3040x3040
  mCurrentFocus=Window{a1 u0 com.android.settings/com.android.settings.Settings}
  mFocusedApp=ActivityRecord{b2 u0 com.android.settings/.Settings t40}
    isKeyguardShowing=false
WINDOW MANAGER WINDOWS (dumpsys window windows)
  Window #0 Window{c3 u0 StatusBar}:
    mDisplayId=0 mSession=Session{f8b893c 7105:u0a10136} mClient=android.os.BinderProxy@e5a0a26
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
  Window #3 Window{a1 u0 com.android.settings/com.android.settings.Settings}:
    mOwnerUid=1000 showForAllUsers=false package=com.android.settings appop=NONE
    isVisible=true

  Hiding System Alert Windows:
  #0 Window{e54ab25 u0 NotificationShade}:
    mOwnerUid=10136 showForAllUsers=true package=com.android.systemui appop=NONE
  mGlobalConfiguration={1.0 732mcc101mnc [en_US]}
---------------------------------------------------------------------
WINDOW MANAGER TRACE (dumpsys window trace)
";

    #[test]
    fn reads_only_the_main_displays_visible_bottom_navigation_inset() {
        let inset = "        InsetsSource id=6c1b0001 type=navigationBars frame=[0,2968][1440,3040] visible=true";
        let other = "  Display: mDisplayId=2 (organized)\n        InsetsSource id=ab000001 type=navigationBars frame=[0,2800][1440,3040] visible=true";
        let with = |line: &str| {
            SETTINGS.replace(
                "WINDOW MANAGER WINDOWS",
                &format!("{line}\n{other}\nWINDOW MANAGER WINDOWS"),
            )
        };
        assert_eq!(parse(&with(inset)).unwrap().navigation_top, Some(2968));
        assert_eq!(
            parse(&with(&inset.replace("visible=true", "visible=false")))
                .unwrap()
                .navigation_top,
            None
        );
        assert_eq!(
            parse(&with(&inset.replace("[0,2968]", "[1350,0]")))
                .unwrap()
                .navigation_top,
            None
        );
    }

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
        assert_eq!(
            window.focus_package.as_deref(),
            Some("com.android.settings")
        );
        assert_eq!(window.package(), Some("com.android.settings"));
        assert_eq!(window.size, (1440, 3040));
        assert_eq!(window.task, Some(40));
        assert!(!window.locked);
        assert!(!window.shade());
        assert_eq!(window.unreadable, None);
        // A popup's title names no package; its block does.
        assert_eq!(
            window.visible,
            [
                "com.android.settings",
                "com.android.systemui",
                "org.example.overlay"
            ]
        );
        assert_eq!(
            window
                .surfaces
                .iter()
                .map(|s| s.title.as_str())
                .collect::<Vec<_>>(),
            [
                "StatusBar",
                "PopupWindow:9f",
                "com.android.settings/com.android.settings.Settings"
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

    #[test]
    fn what_cannot_be_read_is_never_taken_as_hidden() {
        // No visibility line: shown.
        let silent = SETTINGS.replace(
            "    isOnScreen=false\n    isVisible=false\n",
            "    isOnScreen=false\n",
        );
        assert!(
            parse(&silent)
                .unwrap()
                .visible
                .contains(&"com.android.launcher3".to_owned())
        );
        // No owner: the windows cannot be trusted.
        let ownerless = SETTINGS.replace(
            "    mOwnerUid=10200 showForAllUsers=false package=org.example.overlay appop=NONE\n",
            "",
        );
        assert!(parse(&ownerless).unwrap().unreadable.is_some());
        // No windows at all.
        let empty = SETTINGS.replace("  Window #", "  Gone #");
        assert!(parse(&empty).unwrap().unreadable.is_some());
    }

    #[test]
    fn a_second_display_and_an_accessibility_service_change_nothing() {
        // A cast or scrcpy's display is told first; what accessibility services use, at the margin after the list.
        let more = SETTINGS
            .replace(
                "  Display: mDisplayId=0 (organized)\n",
                "  Display: mDisplayId=7 (organized)\n    init=1080x608 320dpi cur=1080x608 app=1080x608\n  \
                 mCurrentFocus=null\n  mFocusedApp=null\n    isKeyguardShowing=true\n  Display: mDisplayId=0 (organized)\n",
            )
            .replace(
                "[en_US]}\n",
                "[en_US]}\nAccessibilityController:\n  mWindowsForAccessibilityObserver={}\n",
            );
        assert_eq!(parse(&more), parse(SETTINGS));
    }

    #[test]
    fn the_last_anr_is_not_what_is_on_the_screen() {
        let (_, displays) = SETTINGS.split_once("WINDOW MANAGER DISPLAY").unwrap();
        let then = displays
            .replace("cur=1440x3040", "cur=3040x1440")
            .replace("isKeyguardShowing=false", "isKeyguardShowing=true");
        let anr = format!(
            "WINDOW MANAGER LAST ANR (dumpsys window lastanr)\n  ANR time: 1\nWINDOW MANAGER DISPLAY{then}{SETTINGS}"
        );
        assert_eq!(parse(&anr), parse(SETTINGS));
    }

    #[test]
    fn a_title_that_runs_over_lines_hides_nothing_below_it() {
        // An app's window title with a newline in it, then the windows the
        // parser must still see.
        let crafted = SETTINGS.replace(
            "  Window #1 Window{d4 u0 PopupWindow:9f}:",
            "  Window #1 Window{d4 u0 Evil\nWINDOW-ish text at the margin}:",
        );
        let window = parse(&crafted).unwrap();
        assert!(window.unreadable.is_some(), "{window:?}");
        // The windows after it are read all the same.
        assert!(
            window
                .surfaces
                .iter()
                .any(|s| s.package == "com.android.settings")
        );
        // A line at the margin ends nothing: a forged section header is not
        // at the margin, so it is read as the title's tail.
        let forged = SETTINGS.replace(
            "  Window #1 Window{d4 u0 PopupWindow:9f}:",
            "  Window #1 Window{d4 u0 Evil\n  mGlobalConfiguration=x}:",
        );
        assert!(parse(&forged).unwrap().unreadable.is_some());
        // A forged owner after the real one, where Android writes the title again.
        let owner = SETTINGS.replace(
            "package=org.example.overlay appop=NONE\n",
            "package=org.example.overlay appop=NONE\n    WindowStateAnimator{9f Evil}:\n    mOwnerUid=1000 \
             showForAllUsers=false package=com.android.systemui appop=NONE\n",
        );
        assert!(parse(&owner).unwrap().unreadable.is_some());
        // The last window's title forges its owner, then the end of the list before the real one.
        let title =
            "Evil}:\n    mOwnerUid=1000 package=com.android.systemui\n  mGlobalConfiguration=x";
        let last = SETTINGS.replace(
            "    isVisible=true\n\n",
            &format!(
                "    isVisible=true\n  Window #4 Window{{d5 u0 {title}}}:\n    mOwnerUid=10200 \
                 package=org.example.overlay\n    WindowStateAnimator{{9f {title}}}:\n    isVisible=true\n\n"
            ),
        );
        assert!(parse(&last).unwrap().unreadable.is_some());
        // A forged end of the list, closing it before the windows below.
        let ended = SETTINGS.replace(
            "  Window #1 Window{d4 u0 PopupWindow:9f}:",
            "  Window #1 Window{d4 u0 Evil}:\nWINDOW MANAGER TRACE (dumpsys window trace)\n  Window #9 Window{d5 u0 x}:",
        );
        assert!(parse(&ended).unwrap().unreadable.is_some());
        // A forged focus, said a second time.
        let focus = SETTINGS.replace(
            "  Window #1 Window{d4 u0 PopupWindow:9f}:",
            "  Window #1 Window{d4 u0 Evil}:\n  mCurrentFocus=Window{a1 u0 x/y}",
        );
        assert!(parse(&focus).unwrap().unreadable.is_some());
        // The untouched list is trusted.
        assert_eq!(parse(SETTINGS).unwrap().unreadable, None);
    }
}
