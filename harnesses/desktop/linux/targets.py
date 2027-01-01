"""Checks shared by the desktop driver and its isolated tests."""
import re
import time
from urllib.parse import urlsplit


def navigate(entries, args, default_handler, before=lambda: None, files=False):
    # Pass one validated web URI to a registered desktop application.
    url = args["url"]
    file = files and re.match("^file://", url, re.I)
    if not file and not re.match(r"^https?://", url, re.I):
        if not re.match(r"^[a-zA-Z0-9-]+(?:\.[a-zA-Z0-9-]+)+(:[0-9]+)?([/?#]|$)", url):
            raise ValueError("use an HTTP(S) URL or a domain name"
                             + (", or file:/// and a whole path, with %20 for a space" if files else ""))
        url = "https://" + url
    try:
        parsed = urlsplit(url)
        valid = ((parsed.netloc.lower() in ("", "localhost") and parsed.path.startswith("/") if file else parsed.hostname)
                 and parsed.username is None and parsed.port != 0
                 and "%" not in parsed.netloc and "\\" not in url
                 and url.isprintable() and not any(c.isspace() for c in url))
    except ValueError:
        valid = False
    if not valid:
        raise ValueError("invalid web URL, omit credentials and escape spaces")
    # A file goes to what opens web pages too, not to what opens such files.
    scheme = "https" if file else parsed.scheme
    app = default_handler(scheme) if args["app"] == "default" else args["app"]
    entry = entries.get(app)
    if (not entry or not entry.supports_uris() or
            "x-scheme-handler/" + scheme not in (entry.get_supported_types() or [])):
        raise ValueError("no permitted web handler, choose one marked web in apps" if entries
                         else "the startup policy permits no launches")
    before()
    if not entry.launch_uris([url], None):
        raise RuntimeError("browser could not open the URL")
    return {"app": app, "requested": url}


def same_url(requested, observed):
    # Document URLs are bounded to 2048 characters. Never match a cut prefix.
    if not observed or len(observed) >= 2048:
        return False

    def key(url):
        parts = urlsplit(url)
        port = parts.port
        if port is None:
            port = 443 if parts.scheme == "https" else 80
        return parts.scheme, parts.hostname, port, parts.path or "/", parts.query, parts.fragment

    try:
        return key(requested) == key(observed)
    except ValueError:
        return False


def watch_browser(entry, request, active, browser):
    """Follow one GIO submission. A matching title in another browser proves nothing."""
    app = request["app"]
    names = {app.casefold(), app.removesuffix(".desktop").casefold()}
    startup = entry.get_startup_wm_class()
    if startup:
        names.add(startup.casefold())
    deadline = time.monotonic() + 2
    previous = None
    last = None
    while time.monotonic() < deadline:
        current = active()
        last = None
        if current and current == previous and current.get("id") and current["app"].casefold() in names:
            try:
                info = browser()
            except (RuntimeError, ValueError, ImportError):
                info = {}
            if active() == current:
                url = info.get("url")
                dialog = info.get("dialog", False)
                last = current, url, dialog
                if dialog or same_url(request["requested"], url):
                    return last
        previous = current
        time.sleep(.08 if last else .05)
    return last


def close_windows(manager, observed, requested, over=lambda: False):
    """Stop on the first unconfirmed close. Never act on a newly opened window."""
    if not requested or len(requested) != len(set(requested)):
        raise ValueError("choose distinct window IDs from state")

    def eligible(ident, rows):
        prior, current = observed.get(ident), rows.get(ident)
        return (same_window(prior, current) and prior.get("closeable") and current.get("closeable")
                and prior["title"] == current["title"] and prior["kind"] == current["kind"])

    rows = {w["id"]: w for w in manager.windows()}
    if not all(eligible(ident, rows) for ident in requested):
        raise ValueError("stale or unsupported window, check closeable IDs in state")

    closed = []
    facts = dict(closed=closed, pending=[], skipped=[])
    deadline = time.monotonic() + 5
    for i, ident in enumerate(requested):
        try:
            if i:
                rows = {w["id"]: w for w in manager.windows()}
            if (not eligible(ident, rows) or over() or time.monotonic() >= deadline
                    or any(w.get("kind") == "dialog" and w["id"] not in observed for w in rows.values())):
                facts["skipped"] = requested[i:]
                break
            # From here a transport error can leave delivery uncertain.
            facts["pending"] = [ident]
            manager.request_close(ident)
            end = min(deadline, time.monotonic() + .75)
            while manager.is_open(ident):
                if time.monotonic() >= end:
                    facts["skipped"] = requested[i + 1:]
                    return facts
                time.sleep(.02)
            closed.append(ident)
            facts["pending"] = []
        except Exception:
            facts["skipped"] = requested[i + len(facts["pending"]):]
            facts["verification_failed"] = True
            break
    return facts


def same_window(before, now):
    return bool(before and now and before.get("id") and
                all(before.get(k) == now.get(k) for k in ("id", "app", "pid")))


def same_region(before, now, points):
    # Native coordinates. For drags check the entire rectangle between
    # endpoints too. Never accept a resolution change.
    if now.size != before.size or not points:
        return False
    xs, ys = zip(*points)
    def around(margin):
        box = (min(xs)-margin, min(ys)-margin, max(xs)+margin+1, max(ys)+margin+1)
        return before.crop(box), now.crop(box)

    was, is_now = around(16)
    # The edge of something wide, just within reach, is as narrow as a caret there, but not with more around it.
    # Nor does a caret go through all of that, as a divider or a scrollbar does, or is it as low as what
    # makes another digit or sign of one.
    return was.tobytes() == is_now.tobytes() or only_a_caret(*around(24), 6, range(12, 49))


def only_a_caret(before, now, width, heights):
    """Whether all that differs is a blinking caret, up to `width` pixels wide and of one of `heights`, or nothing."""
    from PIL import ImageChops
    delta = ImageChops.difference(now, before)
    box = delta.getbbox()
    if box is None:
        return True
    if box[2] - box[0] > width or box[3] - box[1] not in heights:
        return False
    # A caret fills its bounds. Another letter, or a marker that moved, does not.
    red, green, blue = delta.crop(box).split()
    changed = ImageChops.lighter(red, ImageChops.lighter(green, blue)).histogram()
    return sum(changed[1:]) >= .85 * sum(changed)


def _patch(pixels, point):
    image = pixels()
    if point is None:
        # Page keys move content without changing the window title. Sample
        # across the screen, excluding panels and the browser toolbar.
        w, h = image.size
        return image.size, image.resize((64, 48), box=(0, h // 6, w, h - h // 10)).tobytes()
    # A video or clock away from a pointer action needn't settle.
    x, y = point
    return image.size, image.crop((x - 32, y - 32, x + 33, y + 33)).tobytes()


def settle(cmd, active, pixels, point=None, before=None):
    """Probe after delivery. Stability is a hint, never proof an action succeeded."""
    opening = cmd == "launch"
    local = point is not None and cmd in ("click", "scroll")
    start = time.monotonic()
    deadline = start + (.7 if cmd == "page" else .45 if opening else .32)
    previous = None
    # Smooth scrolling spans several paints. Accessible bounds can lag the
    # last paint, so sample across a longer interval before reading text.
    time.sleep(.32 if cmd == "page" else .06 if local else .035)
    while time.monotonic() < deadline:
        window = active()
        if time.monotonic() >= deadline:
            break
        sample = window, _patch(pixels, point) if local or cmd == "page" else None
        elapsed = time.monotonic() - start
        # Focus can precede window mapping and task switcher updates.
        if window and (window.get("id") or window.get("window")) and sample == previous:
            if not opening or (window != before and elapsed >= .28):
                return True
        previous = sample
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            break
        time.sleep(min(.12 if cmd == "page" else .05, remaining))
    return False
