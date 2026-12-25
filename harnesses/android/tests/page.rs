//! Exercise the mobile page reader against real layout on a local page.
use std::process::Command;

fn read_page(fragment: &str) -> serde_json::Value {
    let dir = tempfile::tempdir().unwrap();
    let page = dir.path().join("rows.html");
    let reader = include_str!("../src/page.js");
    let html = format!(
        "<!doctype html><meta charset=utf-8><body>{fragment}<script>
      const result = {reader};
      document.body.textContent = JSON.stringify(result);
    </script></body>"
    );
    std::fs::write(&page, html).unwrap();
    let output = Command::new("timeout")
        .arg("15")
        .arg(std::env::var_os("CHROMIUM_BIN").expect("set CHROMIUM_BIN for the page reader test"))
        .args([
            "--headless",
            "--disable-gpu",
            "--disable-background-networking",
            "--dump-dom",
        ])
        .arg(format!("--user-data-dir={}", dir.path().display()))
        .arg(page)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let dom = String::from_utf8(output.stdout).unwrap();
    let body = dom
        .split_once("<body>")
        .unwrap()
        .1
        .split_once("</body>")
        .unwrap()
        .0;
    serde_json::from_str(body).unwrap()
}

#[test]
fn a_long_page_still_lists_the_visible_rows_at_the_bottom() {
    let result = read_page(
        r"<script>
        document.body.insertAdjacentHTML('afterbegin', Array.from({length:2200}, (_,i) =>
            '<div><span><b>Row ' + (i+1) + '</b></span></div>').join(''));
        scrollTo(0, document.body.scrollHeight);
    </script>",
    );
    assert!(
        result["i"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row[1] == "Row 2200"),
        "{result}"
    );
}

#[test]
fn only_an_iframe_with_room_for_visible_content_prevents_confirming_absence() {
    for size in [1, 100] {
        let result = read_page(&format!(
            r#"<iframe width="{size}" height="{size}" srcdoc="Visible"></iframe>"#
        ));
        assert_eq!(result["truncated"] == true, size == 100, "{result}");
    }
}

#[test]
fn exhausted_text_or_element_budgets_are_reported() {
    for content in ["<span></span>".repeat(24_001), "<p>Row</p>".repeat(6_001)] {
        let result = read_page(&content);
        assert_eq!(result["truncated"], true);
    }
}

#[test]
fn a_form_s_fields_carry_their_labels_and_states_and_never_a_password() {
    let result = read_page(
        r#"<label>Name <input value="Sam" placeholder="As on the card"></label>
        <label for="p">Password</label><input id="p" type="password" value="hunter2">
        <label>Country <select size="2"><option selected>Japan<option>Peru</select></label>
        <label><input type="checkbox" checked> Remember me</label>
        <label for="p" style="display:block">Too short</label>
        <fieldset disabled><button>Send</button></fieldset><p>One<br>two</p>
        <script>document.querySelector('input').focus()</script>"#,
    );
    let items: Vec<_> = result["i"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| serde_json::json!([i[0], i[1], i[3], i[4]]))
        .collect();
    for item in [
        serde_json::json!(["edit", "Sam", "Name · As on the card", ["focused"]]),
        serde_json::json!(["edit", "", "Password", ["password"]]),
        serde_json::json!(["button", "Japan", "Country", []]),
        serde_json::json!(["check", "Remember me", "", ["checked"]]),
        serde_json::json!(["button", "Send", "", ["disabled"]]),
        serde_json::json!(["text", "One two", "", []]),
        serde_json::json!(["text", "Too short", "", []]),
    ] {
        assert!(items.contains(&item), "{item} is not in {items:?}");
    }
    assert_eq!(items.len(), 7, "a label is listed once: {items:?}");
}

#[test]
fn of_a_text_taller_than_the_view_only_the_part_in_view_is_listed() {
    let result = read_page(
        r"<pre></pre><script>
        document.querySelector('pre').textContent = Array.from({length:2000}, (_,i) => 'Line ' + i).join('\n');
        scrollTo(0, document.body.scrollHeight / 2);
    </script>",
    );
    let text = result["i"][0][1].as_str().unwrap();
    assert!(text.contains("Line 1000"), "{text}");
    assert!(
        !text.contains("Line 0 ") && !text.contains("Line 1999"),
        "{text}"
    );
}
