//! Exercise the mobile page reader against real layout on a local page.
use std::process::Command;

fn read_page(fragment: &str) -> serde_json::Value {
    let dir = tempfile::tempdir().unwrap();
    let page = dir.path().join("rows.html");
    let reader = include_str!("../src/page.js");
    let html = format!(
        "<!doctype html><body>{fragment}<script>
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
