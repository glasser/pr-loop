// Browser-level tests for the web UI, using a real (headless) Chrome via the
// `headless_chrome` crate instead of just unit-testing Rust functions. These
// exist because some bugs only show up in actual DOM/keyboard-event
// handling — see `option_q_rewraps_paragraph_and_confirms_hooks_work` below,
// which is a regression test for exactly the kind of bug that motivated this
// file: a Mac Option+Q shortcut that silently typed "œ" instead of firing,
// because macOS remaps `KeyboardEvent.key` under Option to a composed
// character. That bug was invisible to `cargo test` before this file existed.
//
// `headless_chrome`'s `fetch` Cargo feature (see Cargo.toml) downloads and
// caches a pinned "known good" Chromium build the first time it's needed, so
// these tests don't depend on whatever Chrome happens to be on the machine.
// They run as part of the default `cargo test` — this project has no CI and
// isn't developed often enough for a fast/offline default to matter more
// than just running everything every time.

use super::*;
use headless_chrome::protocol::cdp::Input;
use headless_chrome::{Browser, Element, Tab};
use std::net::TcpListener;

/// `navigate_to` + `wait_for_element` in one call, retrying the whole
/// navigation a couple of times on failure. `headless_chrome`/CDP session
/// setup has some inherent one-shot flakiness around a freshly created tab's
/// very first navigation (independent of anything in the app — observed
/// with no JS exception and no failed network request on the failing
/// attempt), so a fresh `navigate_to` retry is more reliable here than
/// leaning harder on a single `wait_for_element`'s internal polling.
fn navigate_and_wait_for<'a>(tab: &'a Tab, url: &str, selector: &str) -> Element<'a> {
    let mut last_err = None;
    for attempt in 0..3 {
        if attempt > 0 {
            thread::sleep(Duration::from_millis(300));
        }
        tab.navigate_to(url).expect("navigate");
        match tab.wait_for_element(selector) {
            Ok(el) => return el,
            Err(e) => last_err = Some(e),
        }
    }
    panic!(
        "never found {selector:?} at {url} after retries: {:?}",
        last_err.unwrap()
    );
}

/// Serves `state` from a fresh in-process HTTP server (no GitHub calls — the
/// state is a fixture, and there's no poll loop) and returns its base URL.
/// The server thread runs for the rest of the process's life, which is fine:
/// each test binds an OS-assigned port, and the test process exits when done.
/// Uses a fixed `"test-instance"` server id — see
/// `start_test_server_with_instance_id` for tests that need to change it
/// mid-test (e.g. to simulate a hub restart).
fn start_test_server(state: State) -> String {
    start_test_server_with_instance_id(state, Arc::new(Mutex::new("test-instance".to_string())))
}

/// Like `start_test_server`, but the server's reported `server_instance_id`
/// is read fresh from `instance_id` on every request, so a test can mutate
/// it after the page has loaded to simulate the hub having restarted.
fn start_test_server_with_instance_id(state: State, instance_id: Arc<Mutex<String>>) -> String {
    start_test_server_full(state, instance_id, None)
}

/// Like `start_test_server`, but `/api/state` reports in-progress loops from
/// `loops_dir` (see `crate::loops`) instead of never reporting any.
fn start_test_server_with_loops_dir(state: State, loops_dir: PathBuf) -> String {
    start_test_server_full(
        state,
        Arc::new(Mutex::new("test-instance".to_string())),
        Some(loops_dir),
    )
}

fn start_test_server_full(
    state: State,
    instance_id: Arc<Mutex<String>>,
    loops_dir: Option<PathBuf>,
) -> String {
    let shared = Arc::new(Shared {
        pr_context: PrContext {
            owner: "glasser".to_string(),
            repo: "pr-loop-test-repo".to_string(),
            pr_number: 1,
        },
        state: Mutex::new(state),
        trigger: (Mutex::new(false), Condvar::new()),
        checkout_path: Mutex::new(PathBuf::from("/tmp")),
        claude_pid: Mutex::new(None),
        last_seen: Mutex::new(Instant::now()),
        merged: AtomicBool::new(false),
        stop: AtomicBool::new(false),
        loops_dir,
    });

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
    let port = listener.local_addr().expect("local_addr").port();
    let server = tiny_http::Server::from_listener(listener, None).expect("tiny_http server");

    let allowed = crate::hub_guard::AllowedHosts::new(&[], port, &[]);
    thread::spawn(move || {
        let empty_peers: Vec<PeerInfo> = Vec::new();
        for request in server.incoming_requests() {
            // the same checks the hub makes before routing to a tracker
            if let Err(refusal) = crate::hub_guard::check_request(&allowed, &request) {
                let _ = crate::hub_guard::refuse(request, refusal);
                continue;
            }
            let path = request.url().split('?').next().unwrap_or("/").to_string();
            let current_id = instance_id.lock().unwrap().clone();
            let ctx = RequestContext {
                update_available: false,
                peers: &empty_peers,
                server_instance_id: &current_id,
            };
            let _ = handle_request(request, &path, &shared, &ctx);
        }
    });

    format!("http://127.0.0.1:{port}/")
}

fn pr_dto(state: &'static str, is_draft: bool, is_in_merge_queue: bool) -> PrDto {
    PrDto {
        owner: "glasser".to_string(),
        repo: "pr-loop-test-repo".to_string(),
        pr_number: 1,
        title: Some("Test PR".to_string()),
        url: None,
        state,
        is_draft,
        is_in_merge_queue,
    }
}

fn one_commit_state(message_body: &str) -> State {
    State {
        pr: Some(PrDto {
            owner: "glasser".to_string(),
            repo: "pr-loop-test-repo".to_string(),
            pr_number: 1,
            title: Some("Test PR".to_string()),
            url: None,
            state: "open",
            is_draft: false,
            is_in_merge_queue: false,
        }),
        commits: vec![CommitDto {
            sha: "abc123def456".to_string(),
            abbreviated_sha: "abc123d".to_string(),
            message_headline: "Headline unaffected by rewrap".to_string(),
            message_body_first_line: None,
            message_body: message_body.to_string(),
            committed_date: "2024-01-01T00:00:00Z".to_string(),
            author_name: None,
            author_login: None,
            url: "https://example.com/commit/abc123def456".to_string(),
            pending_reword: None,
        }],
        ..Default::default()
    }
}

/// `open all` on the commits panel opens every commit, oldest first (the
/// panel lists them newest on top, so bottom to top), all from the one click.
/// As in the inbox test, `window.open` is replaced with a recorder.
#[test]
fn open_all_commits_opens_oldest_first_in_one_click() {
    let mut state = one_commit_state("");
    let template = state.commits[0].clone();
    // newest first, as the hub stores them
    state.commits = ["c3", "c2", "c1"]
        .iter()
        .map(|sha| CommitDto {
            sha: sha.to_string(),
            url: format!("https://github.com/glasser/pr-loop-test-repo/pull/1/commits/{sha}"),
            ..template.clone()
        })
        .collect();
    let base = start_test_server(state);
    let browser = Browser::default().expect("launch/fetch Chromium");
    let tab = browser.new_tab().expect("open tab");
    navigate_and_wait_for(&tab, &base, "#open-all-commits");

    tab.evaluate(
        "window.__opened = []; window.__allow = true;
         window.open = (url, target) => { window.__opened.push([url, target, window.__inClick === true]);
                                          return window.__allow ? {} : null; };
         const b = document.getElementById('open-all-commits');
         b.addEventListener('click', () => { window.__inClick = true; }, true);
         b.addEventListener('click', () => { window.__inClick = false; });",
        false,
    )
    .expect("stub window.open");
    tab.find_element("#open-all-commits").expect("open all").click().expect("click");
    wait_for_js(&tab, "window.__opened.length > 0");
    let url = |sha: &str| format!("https://github.com/glasser/pr-loop-test-repo/pull/1/commits/{sha}");
    assert_eq!(
        js_json(&tab, "window.__opened"),
        serde_json::json!([[url("c1"), "_blank", true], [url("c2"), "_blank", true], [url("c3"), "_blank", true]])
    );
    assert_eq!(js_json(&tab, "document.getElementById('open-commits-notice')"), serde_json::Value::Null);

    // A pop-up blocker: say what happened.
    tab.evaluate("window.__opened = []; window.__allow = false;", false).expect("evaluate");
    tab.find_element("#open-all-commits").expect("open all").click().expect("click");
    wait_for_js(&tab, "document.getElementById('open-commits-notice') !== null");
    assert_eq!(
        js_string(&tab, "document.getElementById('open-commits-notice').textContent"),
        "⚠ Your browser blocked 3 of 3 tabs. Allow pop-ups for this page, then try again."
    );
}

/// Fast, no-browser check that every asset `index.html` references under
/// `vendor/` is actually served (and with a sane content type) — the failure
/// mode being a typo'd path or a route that never got wired up in
/// `handle_request`, which the browser tests below wouldn't distinguish from
/// "no Chrome available in this environment".
#[test]
fn vendor_assets_are_served() {
    let base = start_test_server(State::default());

    let paths = [
        ("vendor/preact.mjs", "text/javascript"),
        ("vendor/hooks.mjs", "text/javascript"),
        ("vendor/htm.mjs", "text/javascript"),
        ("vendor/markdown-it.mjs", "text/javascript"),
        ("vendor/markdown-it-emoji.mjs", "text/javascript"),
        ("vendor/highlightjs.mjs", "text/javascript"),
        ("vendor/github-markdown.min.css", "text/css"),
        ("vendor/highlightjs-github.min.css", "text/css"),
    ];

    for (path, expected_content_type) in paths {
        let resp = reqwest::blocking::get(format!("{base}{path}")).expect("request");
        assert_eq!(resp.status(), 200, "GET {path}");
        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        assert!(
            content_type.starts_with(expected_content_type),
            "{path} content-type was {content_type:?}, expected to start with {expected_content_type:?}"
        );
    }
}

/// Regression test for the Option+Q Mac bug: dispatches the exact CDP event
/// sequence real macOS sends for Option+Q (code=KeyQ, a composed "char" event
/// with key/text="œ") rather than the crate's `press_key_with_modifiers`,
/// whose static US-keyboard-layout table doesn't model macOS's Option-key
/// character composition — it would send key="q" and pass against both the
/// buggy and the fixed code, proving nothing.
///
/// Along the way this also confirms preact/hooks actually work end-to-end
/// against the vendored (not CDN) build: opening the modal is driven by
/// `useState`, so a hooks regression (e.g. `preact` and `preact/hooks`
/// resolving to two separate module instances) would show up as the modal
/// simply never appearing.
#[test]
fn option_q_rewraps_paragraph_and_confirms_hooks_work() {
    let base = start_test_server(one_commit_state(
        "Second paragraph here, also fairly long, to make sure paragraph boundary \
         detection works correctly when there is more than one paragraph in the \
         message body.",
    ));

    let browser = Browser::default().expect(
        "launch/fetch Chromium — see the `fetch` feature on the headless_chrome dev-dependency",
    );
    let tab = browser.new_tab().expect("open tab");
    navigate_and_wait_for(&tab, &base, ".edit-btn")
        .click()
        .expect("click edit button");

    let textarea = tab
        .wait_for_element(".reword-modal textarea")
        .expect("modal textarea should appear (useState-driven — a hooks regression breaks this)");
    textarea.focus().expect("focus textarea");

    // Place the cursor inside the body paragraph (not the headline).
    textarea
        .call_js_fn(
            "function() { const i = this.value.indexOf('Second paragraph'); this.setSelectionRange(i + 3, i + 3); }",
            vec![],
            false,
        )
        .expect("place cursor");

    // rawKeyDown, char (the composed "œ"), keyUp — the same three-event
    // sequence real macOS sends for Option+Q. modifiers: 1 = Alt (per the
    // CDP Input.dispatchKeyEvent spec).
    tab.call_method(Input::DispatchKeyEvent {
        Type: Input::DispatchKeyEventTypeOption::RawKeyDown,
        modifiers: Some(1),
        code: Some("KeyQ".to_string()),
        windows_virtual_key_code: Some(81),
        native_virtual_key_code: Some(81),
        key: None,
        text: None,
        unmodified_text: None,
        key_identifier: None,
        timestamp: None,
        auto_repeat: None,
        is_keypad: None,
        is_system_key: None,
        location: None,
        commands: None,
    })
    .expect("dispatch rawKeyDown");
    tab.call_method(Input::DispatchKeyEvent {
        Type: Input::DispatchKeyEventTypeOption::Char,
        modifiers: Some(1),
        code: Some("KeyQ".to_string()),
        key: Some("œ".to_string()),
        text: Some("œ".to_string()),
        unmodified_text: Some("q".to_string()),
        windows_virtual_key_code: None,
        native_virtual_key_code: None,
        timestamp: None,
        key_identifier: None,
        auto_repeat: None,
        is_keypad: None,
        is_system_key: None,
        location: None,
        commands: None,
    })
    .expect("dispatch char");
    tab.call_method(Input::DispatchKeyEvent {
        Type: Input::DispatchKeyEventTypeOption::KeyUp,
        modifiers: Some(1),
        code: Some("KeyQ".to_string()),
        key: Some("œ".to_string()),
        windows_virtual_key_code: Some(81),
        native_virtual_key_code: Some(81),
        text: None,
        unmodified_text: None,
        key_identifier: None,
        timestamp: None,
        auto_repeat: None,
        is_keypad: None,
        is_system_key: None,
        location: None,
        commands: None,
    })
    .expect("dispatch keyUp");

    thread::sleep(Duration::from_millis(200));

    let value: serde_json::Value = textarea
        .call_js_fn("function() { return this.value }", vec![], false)
        .expect("read textarea value")
        .value
        .expect("value present");
    let value = value.as_str().expect("value is a string").to_string();

    assert!(
        !value.contains('œ'),
        "Option+Q must not type œ into the textarea — got:\n{value}"
    );
    assert!(
        value.contains("Second paragraph here, also fairly long"),
        "paragraph content should survive the rewrap — got:\n{value}"
    );
    assert!(
        value.lines().all(|l| l.chars().count() <= 72),
        "rewrapped lines should fit in 72 columns — got:\n{value}"
    );
}

/// The reword textarea draws a column-72 ruler (a background-image
/// gradient) so it's visible while typing that a long line is soft-wrapping
/// on-screen rather than actually broken — CSS-only, so nothing in
/// `cargo test`'s Rust unit tests would catch this regressing.
#[test]
fn reword_textarea_shows_a_soft_wrap_ruler() {
    let base = start_test_server(one_commit_state(""));

    let browser = Browser::default().expect("launch/fetch Chromium");
    let tab = browser.new_tab().expect("open tab");
    navigate_and_wait_for(&tab, &base, ".edit-btn")
        .click()
        .expect("click edit button");
    tab.wait_for_element(".reword-modal textarea")
        .expect("modal textarea should appear");

    let background_image: serde_json::Value = tab
        .evaluate(
            "getComputedStyle(document.querySelector('.reword-modal textarea')).backgroundImage",
            false,
        )
        .expect("read computed backgroundImage")
        .value
        .expect("value present");
    let background_image = background_image.as_str().expect("value is a string");

    assert!(
        background_image.contains("gradient"),
        "reword textarea should draw a ruler via a background gradient — got:\n{background_image}"
    );
}

/// The badge is pure rendering logic (github.com-style icon/label from
/// `pr.state` + `is_draft` + `is_in_merge_queue`), so this could in principle
/// be a Rust unit test if that logic lived in Rust — it doesn't, it's inline
/// JS in index.html, so a browser is the only way to actually exercise it.
#[test]
fn pr_status_badge_renders_for_each_state() {
    let browser = Browser::default().expect("launch/fetch Chromium");

    let cases = [
        ("open", false, false, "open", "Open"),
        ("open", true, false, "draft", "Draft"),
        ("open", false, true, "queued", "Queued to merge"),
        ("closed", false, false, "closed", "Closed"),
        ("merged", false, false, "merged", "Merged"),
    ];

    for (pr_state, is_draft, is_in_merge_queue, expected_class, expected_label) in cases {
        let base = start_test_server(State {
            pr: Some(pr_dto(pr_state, is_draft, is_in_merge_queue)),
            ..Default::default()
        });

        let tab = browser.new_tab().expect("open tab");
        let badge = navigate_and_wait_for(&tab, &base, ".pr-status");

        let class = badge.get_attribute_value("class").unwrap().unwrap_or_default();
        let text = badge.get_inner_text().unwrap();

        assert!(
            class.split(' ').any(|c| c == expected_class),
            "state={pr_state} draft={is_draft} queued={is_in_merge_queue}: class was {class:?}, expected to contain {expected_class:?}"
        );
        assert!(
            text.contains(expected_label),
            "state={pr_state} draft={is_draft} queued={is_in_merge_queue}: text was {text:?}, expected to contain {expected_label:?}"
        );

        tab.close(false).ok();
    }
}

/// The header shows "looping" while a `--wait-until-*` record for this PR
/// exists (with a live PID), adds "until happy" only for the
/// `--wait-until-actionable-or-happy` mode, and shows nothing otherwise —
/// including when the only record is for a different PR.
#[test]
fn loop_pill_reflects_in_progress_waits() {
    let browser = Browser::default().expect("launch/fetch Chromium");

    let record = |pr_number: u64, mode: loops::LoopMode| loops::LoopRecord {
        // Our own PID, so the liveness check passes.
        pid: std::process::id(),
        owner: "glasser".to_string(),
        repo: "pr-loop-test-repo".to_string(),
        pr_number,
        mode,
        checkout_path: "/tmp".to_string(),
        claude_pid: None,
        claude_session_id: None,
        started_at: loops::now_secs(),
        timeout_secs: 1800,
    };
    let cases = [
        (Some(record(1, loops::LoopMode::Actionable)), Some("⟳ looping")),
        (Some(record(1, loops::LoopMode::UntilHappy)), Some("⟳ looping until happy")),
        (Some(record(2, loops::LoopMode::Actionable)), None),
        (None, None),
    ];

    for (i, (rec, expected)) in cases.into_iter().enumerate() {
        let dir = std::env::temp_dir().join(format!(
            "pr-loop-browser-loops-{}-{}",
            std::process::id(),
            i
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let _guard = rec.as_ref().map(|r| loops::register(&dir, r).unwrap());

        let base = start_test_server_with_loops_dir(
            State { pr: Some(pr_dto("open", false, false)), ..Default::default() },
            dir.clone(),
        );
        let tab = browser.new_tab().expect("open tab");
        // The first render happens after the first /api/state response, so
        // once the header is up, loop_mode has been applied.
        navigate_and_wait_for(&tab, &base, ".pr-status");
        let pill = tab.find_element(".loop-pill").ok().map(|e| e.get_inner_text().unwrap());
        assert_eq!(pill.as_deref(), expected, "case {i}");

        tab.close(false).ok();
        drop(_guard);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Escape is not subject to the OS key-composition quirk that
/// `option_q_rewraps_paragraph_and_confirms_hooks_work` guards against, so
/// the crate's high-level `press_key` (unlike a Mac Option+letter) is a
/// faithful stand-in for a real keypress here.
#[test]
fn escape_closes_reword_modal_without_saving() {
    let base = start_test_server(one_commit_state("Some commit body."));

    let browser = Browser::default().expect("launch/fetch Chromium");
    let tab = browser.new_tab().expect("open tab");
    navigate_and_wait_for(&tab, &base, ".edit-btn")
        .click()
        .expect("click edit button");
    let textarea = tab
        .wait_for_element(".reword-modal textarea")
        .expect("modal should open");
    textarea.focus().expect("focus textarea");

    tab.press_key("Escape").expect("press Escape");
    thread::sleep(Duration::from_millis(150));

    let modal_gone: bool = tab
        .evaluate("!document.querySelector('.reword-modal')", false)
        .expect("evaluate")
        .value
        .and_then(|v| v.as_bool())
        .expect("boolean result");
    assert!(modal_gone, "Escape should close the reword modal");

    // No pending-reword request should have been created — Escape cancels,
    // it doesn't submit. (No network call happens either way here since we
    // never clicked "Request reword", but this also guards against a future
    // change accidentally wiring Escape to submit.)
    let pending_reword_shown: bool = tab
        .evaluate("!!document.querySelector('.reword-pending')", false)
        .expect("evaluate")
        .value
        .and_then(|v| v.as_bool())
        .expect("boolean result");
    assert!(!pending_reword_shown, "Escape must not create a reword request");
}

/// Confirms the vendored markdown-it + markdown-it-emoji + highlight.js
/// bundle actually still renders correctly end-to-end (fenced code gets
/// syntax-highlighted, emoji shortcodes get replaced) — nothing else tests
/// that these libraries still *work*, only that their files are servable
/// (`vendor_assets_are_served`).
#[test]
fn comment_body_renders_markdown_emoji_and_code_highlighting() {
    let state = State {
        pr: Some(pr_dto("open", false, false)),
        threads: vec![ThreadDto {
            id: "thread-1".to_string(),
            is_resolved: false,
            is_outdated: false,
            is_paperclip: false,
            is_in_progress: false,
            started_by_me: true,
            path: None,
            line: None,
            comments: vec![CommentDto {
                id: "comment-1".to_string(),
                author: "octocat".to_string(),
                body: "Nice work :tada:\n\n```rust\nfn main() {}\n```".to_string(),
                diff_hunk: None,
                url: None,
                created_at: None,
            }],
        }],
        ..Default::default()
    };
    let base = start_test_server(state);

    let browser = Browser::default().expect("launch/fetch Chromium");
    let tab = browser.new_tab().expect("open tab");
    let body = navigate_and_wait_for(&tab, &base, ".comment-body");
    let html = body.get_content().expect("get rendered HTML");

    assert!(
        html.contains('🎉'),
        "markdown-it-emoji should replace :tada: with 🎉 — got:\n{html}"
    );
    assert!(
        html.contains("hljs language-rust"),
        "fenced rust code should be routed through the highlight.js fence renderer — got:\n{html}"
    );
    assert!(
        html.contains("hljs-"),
        "highlight.js should emit at least one hljs-* token span — got:\n{html}"
    );
}

fn thread_dto(id: &str, started_by_me: bool, author: &str) -> ThreadDto {
    ThreadDto {
        id: id.to_string(),
        is_resolved: false,
        is_outdated: false,
        is_paperclip: false,
        is_in_progress: false,
        started_by_me,
        path: Some("src/main.rs".to_string()),
        line: Some(1),
        comments: vec![CommentDto {
            id: format!("{id}-c1"),
            author: author.to_string(),
            body: "Please take a look at this".to_string(),
            diff_hunk: None,
            url: None,
            created_at: None,
        }],
    }
}

/// Regression test for the "only mine by default" thread filter: threads
/// someone else (or a bot) started shouldn't clutter the default view, but
/// must still be reachable via the "show all" checkbox. Also checks the
/// checkbox's label names the starter.
#[test]
fn mine_only_filter_hides_threads_started_by_others_until_toggled() {
    let base = start_test_server(State {
        pr: Some(pr_dto("open", false, false)),
        threads: vec![
            thread_dto("mine", true, "glasser"),
            thread_dto("bots", false, "coderabbitai"),
        ],
        ..Default::default()
    });

    let browser = Browser::default().expect("launch/fetch Chromium");
    let tab = browser.new_tab().expect("open tab");
    navigate_and_wait_for(&tab, &base, ".thread");

    let thread_count = |tab: &Tab| -> i64 {
        tab.evaluate("document.querySelectorAll('.thread').length", false)
            .expect("evaluate")
            .value
            .and_then(|v| v.as_i64())
            .expect("count is a number")
    };
    assert_eq!(
        thread_count(&tab),
        1,
        "only the thread the authenticated user started should show by default"
    );

    let checkbox_label = tab
        .wait_for_element(".thread-filter-bar label")
        .expect("filter checkbox label")
        .get_inner_text()
        .unwrap();
    // Exact substring, not just `contains("1 thread")` — that would also
    // match the htm whitespace-collapsing regression where a line break
    // between two `${...}` expressions silently ate the space, rendering
    // "1 threadstarted by @coderabbitai".
    assert!(
        checkbox_label.contains("1 thread started by @coderabbitai"),
        "checkbox label should read \"1 thread started by @coderabbitai\" — got {checkbox_label:?}"
    );

    tab.wait_for_element(".thread-filter-bar input[type=checkbox]")
        .expect("filter checkbox")
        .click()
        .expect("click checkbox");
    thread::sleep(Duration::from_millis(150));

    assert_eq!(
        thread_count(&tab),
        2,
        "checking \"show all\" should reveal the bot-started thread too"
    );
}

/// The filter checkbox is pure overhead when every unresolved thread is
/// already the user's own — it should not render at all in that case.
#[test]
fn filter_checkbox_absent_when_no_other_starters() {
    let base = start_test_server(State {
        pr: Some(pr_dto("open", false, false)),
        threads: vec![thread_dto("mine", true, "glasser")],
        ..Default::default()
    });

    let browser = Browser::default().expect("launch/fetch Chromium");
    let tab = browser.new_tab().expect("open tab");
    navigate_and_wait_for(&tab, &base, ".thread");

    let checkbox_present: bool = tab
        .evaluate("!!document.querySelector('.thread-filter-bar')", false)
        .expect("evaluate")
        .value
        .and_then(|v| v.as_bool())
        .expect("boolean result");
    assert!(
        !checkbox_present,
        "no filter checkbox should render when there's nobody else's thread to hide"
    );
}

/// Regression test for the "@foo, @bar, and @baz" listing: distinct
/// starters, deduplicated, joined with a proper Oxford-comma "and".
#[test]
fn filter_checkbox_lists_distinct_starters_by_name() {
    let base = start_test_server(State {
        pr: Some(pr_dto("open", false, false)),
        threads: vec![
            thread_dto("t1", false, "coderabbitai"),
            thread_dto("t2", false, "reviewer-a"),
            // Same starter as t1 again — shouldn't be listed twice.
            thread_dto("t3", false, "coderabbitai"),
            thread_dto("t4", false, "reviewer-b"),
        ],
        ..Default::default()
    });

    let browser = Browser::default().expect("launch/fetch Chromium");
    let tab = browser.new_tab().expect("open tab");
    let label = navigate_and_wait_for(&tab, &base, ".thread-filter-bar label");
    let text = label.get_inner_text().unwrap();

    assert!(
        text.contains("4 threads started by @coderabbitai, @reviewer-a, and @reviewer-b"),
        "should count all 4 threads and list each distinct starter once, joined with an Oxford comma — got {text:?}"
    );
}

/// Regression test for the empty-state clean-up prompt: when nothing needs
/// review but `clean-threads` would still delete stale pure-Claude threads,
/// the UI offers a two-click confirm. Deliberately never completes the
/// second click here — that would hit `/api/clean-threads`, which deletes
/// real GitHub comments and has no place in an automated test.
#[test]
fn empty_state_clean_up_button_requires_a_second_click_to_confirm() {
    let base = start_test_server(State {
        pr: Some(pr_dto("open", false, false)),
        threads: vec![],
        cleanable_thread_count: 2,
        // The empty-state cleanup prompt only renders once a GitHub fetch
        // has actually completed — otherwise the UI shows "Waiting for
        // first GitHub fetch…" instead.
        last_fetched_at: Some("2024-01-01T00:00:00Z".to_string()),
        ..Default::default()
    });

    let browser = Browser::default().expect("launch/fetch Chromium");
    let tab = browser.new_tab().expect("open tab");
    let button = navigate_and_wait_for(&tab, &base, ".cleanup-prompt button.danger");
    assert_eq!(button.get_inner_text().unwrap().trim(), "Clean up 2");

    button.click().expect("first click arms confirmation");
    thread::sleep(Duration::from_millis(150));
    let armed = tab
        .wait_for_element(".cleanup-prompt button.danger")
        .expect("button still present after arming");
    assert_eq!(armed.get_inner_text().unwrap().trim(), "Really delete 2?");

    let cancel = tab
        .wait_for_element(".cleanup-prompt button:not(.danger)")
        .expect("cancel button appears once armed");
    assert_eq!(cancel.get_inner_text().unwrap().trim(), "Cancel");
    cancel.click().expect("click cancel");
    thread::sleep(Duration::from_millis(150));

    let disarmed = tab
        .wait_for_element(".cleanup-prompt button.danger")
        .expect("button still present after cancel");
    assert_eq!(disarmed.get_inner_text().unwrap().trim(), "Clean up 2");
}

/// No browser needed — this just confirms the server-side substitution that
/// `reload_pill_appears_after_hub_restarts_since_page_load` (below) relies
/// on: `/` is stamped with the serving process's instance id rather than
/// leaking the raw placeholder to the client.
#[test]
fn index_html_is_stamped_with_the_server_instance_id() {
    let base = start_test_server(State::default());
    let resp = reqwest::blocking::get(&base).expect("request");
    assert_eq!(resp.status(), 200);
    let body = resp.text().expect("body");
    assert!(
        body.contains(r#"const SERVER_INSTANCE_ID = "test-instance";"#),
        "index.html should have its instance-id placeholder substituted — got a body without it"
    );
    assert!(
        !body.contains("__PR_LOOP_SERVER_INSTANCE_ID__"),
        "the raw placeholder token must never reach the client"
    );
}

/// Regression test for frontend/backend version skew: if the hub restarts
/// while a tab is already open (detected via a changed `server_instance_id`
/// on `/api/state`), the tab should offer a reload rather than silently
/// keep running JS that may no longer match the server it's talking to.
#[test]
fn reload_pill_appears_after_hub_restarts_since_page_load() {
    let instance_id = Arc::new(Mutex::new("instance-a".to_string()));
    let base = start_test_server_with_instance_id(
        State {
            pr: Some(pr_dto("open", false, false)),
            last_fetched_at: Some("2024-01-01T00:00:00Z".to_string()),
            ..Default::default()
        },
        Arc::clone(&instance_id),
    );

    let browser = Browser::default().expect("launch/fetch Chromium");
    let tab = browser.new_tab().expect("open tab");
    navigate_and_wait_for(&tab, &base, "#header");

    let reload_pill_text = |tab: &Tab| -> Option<String> {
        tab.find_element(".restart-pill").ok().map(|el| el.get_inner_text().unwrap_or_default())
    };
    assert!(
        reload_pill_text(&tab).is_none(),
        "no reload prompt should show before the server's instance id ever changes"
    );

    *instance_id.lock().unwrap() = "instance-b".to_string();
    // The page polls /api/state every 1s.
    thread::sleep(Duration::from_millis(1300));

    let text = reload_pill_text(&tab).expect("reload pill should appear once the instance id changes");
    assert!(
        text.to_lowercase().contains("reload"),
        "pill should prompt a reload, not a restart, since no code update is pending — got {text:?}"
    );
}

/// Like `start_test_server`, but also hands back the `Shared` handle so a
/// test can mutate `state` after the page has loaded — e.g. to simulate the
/// poll loop picking up a rebase that changed which commits exist.
fn start_test_server_with_shared_state(state: State) -> (String, Arc<Shared>) {
    let shared = Arc::new(Shared {
        pr_context: PrContext {
            owner: "glasser".to_string(),
            repo: "pr-loop-test-repo".to_string(),
            pr_number: 1,
        },
        state: Mutex::new(state),
        trigger: (Mutex::new(false), Condvar::new()),
        checkout_path: Mutex::new(PathBuf::from("/tmp")),
        claude_pid: Mutex::new(None),
        last_seen: Mutex::new(Instant::now()),
        merged: AtomicBool::new(false),
        stop: AtomicBool::new(false),
        loops_dir: None,
    });

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
    let port = listener.local_addr().expect("local_addr").port();
    let server = tiny_http::Server::from_listener(listener, None).expect("tiny_http server");

    let shared_for_server = Arc::clone(&shared);
    let allowed = crate::hub_guard::AllowedHosts::new(&[], port, &[]);
    thread::spawn(move || {
        let empty_peers: Vec<PeerInfo> = Vec::new();
        for request in server.incoming_requests() {
            // the same checks the hub makes before routing to a tracker
            if let Err(refusal) = crate::hub_guard::check_request(&allowed, &request) {
                let _ = crate::hub_guard::refuse(request, refusal);
                continue;
            }
            let path = request.url().split('?').next().unwrap_or("/").to_string();
            let ctx = RequestContext {
                update_available: false,
                peers: &empty_peers,
                server_instance_id: "test-instance",
            };
            let _ = handle_request(request, &path, &shared_for_server, &ctx);
        }
    });

    (format!("http://127.0.0.1:{port}/"), shared)
}

/// Regression test: the reword modal is keyed by commit sha (see the
/// `data.commits.map` call in index.html), so when the underlying commit
/// disappears from state — e.g. Claude rebased, amended, or split it into
/// different commits while the modal was open — the `Commit` component
/// unmounts and the modal just closes. That's correct: there's no longer a
/// commit to attach the edit to. But it must not silently discard what the
/// user had typed — this is exactly what was reported as a bad experience
/// (typing in the reword modal, the commit list changing underneath, and the
/// modal just closing with the draft gone).
#[test]
fn orphaned_reword_draft_is_preserved_when_its_commit_disappears() {
    let (base, shared) = start_test_server_with_shared_state(one_commit_state("Original body."));

    let browser = Browser::default().expect("launch/fetch Chromium");
    let tab = browser.new_tab().expect("open tab");
    navigate_and_wait_for(&tab, &base, ".edit-btn")
        .click()
        .expect("click edit button");

    let textarea = tab
        .wait_for_element(".reword-modal textarea")
        .expect("modal should open");
    // Set the value directly (rather than typing character-by-character)
    // and dispatch a real `input` event so preact's onInput handler updates
    // `draft` — preact, unlike React, doesn't override the native `value`
    // setter, so this is a faithful stand-in for the user typing.
    textarea
        .call_js_fn(
            "function(v) { this.value = v; this.dispatchEvent(new Event('input', { bubbles: true })); }",
            vec![serde_json::Value::String("MY UNSAVED DRAFT — DO NOT LOSE ME".to_string())],
            false,
        )
        .expect("set draft text");

    // Simulate the 1s poll observing a rebase: the commit being edited is
    // gone, replaced by an unrelated commit (as if it had been split in
    // two). Same sha would just re-render in place; a genuinely different
    // sha is what unmounts the keyed Commit component.
    {
        let mut state = shared.state.lock().unwrap();
        state.commits = vec![CommitDto {
            sha: "deadbeef0000".to_string(),
            abbreviated_sha: "deadbee".to_string(),
            message_headline: "A different commit entirely".to_string(),
            message_body_first_line: None,
            message_body: String::new(),
            committed_date: "2024-01-01T00:00:01Z".to_string(),
            author_name: None,
            author_login: None,
            url: "https://example.com/commit/deadbeef0000".to_string(),
            pending_reword: None,
        }];
    }
    thread::sleep(Duration::from_millis(1300));

    let modal_gone: bool = tab
        .evaluate("!document.querySelector('.reword-modal')", false)
        .expect("evaluate")
        .value
        .and_then(|v| v.as_bool())
        .expect("boolean result");
    assert!(modal_gone, "modal should close once its commit disappears from state");

    let banner = tab
        .wait_for_element(".orphaned-edit")
        .expect("an orphaned-draft banner should appear in place of silently losing the text");
    let banner_text = banner.get_inner_text().expect("banner text");
    assert!(
        banner_text.contains("abc123d"),
        "banner should name the (now-vanished) commit that was being rewritten — got {banner_text:?}"
    );

    let recovered_value: serde_json::Value = tab
        .wait_for_element(".orphaned-edit textarea")
        .expect("orphaned-edit banner should contain the preserved draft")
        .call_js_fn("function() { return this.value }", vec![], false)
        .expect("read textarea value")
        .value
        .expect("value present");
    assert_eq!(
        recovered_value.as_str(),
        Some("MY UNSAVED DRAFT — DO NOT LOSE ME"),
        "the user's draft text must survive the commit disappearing out from under them"
    );
}

// -- The hub's shared nav strip and its /inbox page ---------------------------
//
// These go through `hub::handle` (via `hub::serve_test_hub`), since the nav's
// counts and the inbox come from hub-level routes, not from a PR's tracker.
// The inbox is a cache file the test writes, or a poller on the fake GitHub;
// all of it is made up.

/// Polls `expr` (JavaScript) in the page until it's true.
fn wait_for_js(tab: &Tab, expr: &str) {
    let mut last = None;
    for _ in 0..100 {
        match tab.evaluate(expr, false) {
            Ok(r) if r.value == Some(serde_json::Value::Bool(true)) => return,
            other => last = Some(format!("{:?}", other.map(|r| r.value))),
        }
        thread::sleep(Duration::from_millis(100));
    }
    panic!("never became true: {expr} (last: {last:?})");
}

fn js_string(tab: &Tab, expr: &str) -> String {
    match tab.evaluate(expr, false).expect("evaluate").value {
        Some(serde_json::Value::String(s)) => s,
        other => panic!("{expr} gave {other:?}, not a string"),
    }
}

fn js_json(tab: &Tab, expr: &str) -> serde_json::Value {
    serde_json::from_str(&js_string(tab, &format!("JSON.stringify({expr})"))).expect("JSON")
}

fn nav_text(tab: &Tab, id: &str) -> String {
    js_string(tab, &format!("document.getElementById('{id}').textContent"))
}

fn inbox_thread(id: &str, number: &str, title: &str, reason: &str, updated_at: String) -> crate::inbox::Thread {
    let url = format!("https://github.com/acme/widgets/pull/{number}");
    crate::inbox::Thread {
        id: id.into(),
        reason: reason.into(),
        unread: false,
        updated_at,
        last_read_at: None,
        repo: "acme/widgets".into(),
        author: None,
        number: number.into(),
        title: title.into(),
        kind: "PullRequest".into(),
        repo_id: "777".into(),
        page: url.clone(),
        anchor: String::new(),
        url,
        notified: None,
        activity: None,
        last: Some(crate::inbox::Last { who: "alice".into(), what: "commented".into(), body: "words from alice".into() }),
        last_key: None,
        referrer: None,
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

/// Three threads (one with markup for a title and for a comment, one whose
/// link isn't a GitHub page) and one review request.
fn sample_inbox() -> crate::inbox::Cache {
    let now = unix_now();
    let iso = crate::inbox::rules::iso;
    let mut hostile = inbox_thread(
        "2",
        "43",
        r#"<img src=x onerror="window.__pwned = 1"> & <b>bold</b>"#,
        "author",
        iso(now - 2 * 3600),
    );
    hostile.last = Some(crate::inbox::Last {
        who: "mallory".into(),
        what: "reviewed".into(),
        body: "<script>window.__pwned = 2</script>".into(),
    });
    let mut unlinked = inbox_thread("3", "44", "No link for this one", "state_change", iso(now - 3 * 86400));
    unlinked.url = "javascript:window.__pwned=3".into();
    unlinked.last = Some(crate::inbox::Last { who: "bob".into(), what: "merged".into(), body: String::new() });
    crate::inbox::Cache {
        fetched_at: now - 30,
        threads: vec![inbox_thread("1", "42", "Add a frobnicator", "mention", iso(now - 300)), hostile, unlinked],
        hidden: vec![inbox_thread("9", "99", "Hidden thing", "mention", iso(now))],
        reviews: vec![crate::inbox::Review {
            repo: "acme/gadgets".into(),
            number: 8,
            title: "Please <i>look</i>".into(),
            author: "carol".into(),
            updated_at: iso(now - 5 * 3600),
            url: "https://github.com/acme/gadgets/pull/8".into(),
        }],
        ..Default::default()
    }
}

fn write_inbox_cache(tag: &str, cache: &crate::inbox::Cache) -> PathBuf {
    let path = crate::inbox::testutil::tempdir(tag).join("inbox.json");
    std::fs::write(&path, serde_json::to_string(cache).unwrap()).unwrap();
    path
}

/// A hub with no PRs whose inbox is this cache file (nothing polls).
fn hub_with_inbox_cache(path: Option<PathBuf>) -> String {
    let port = crate::hub::serve_test_hub(Vec::new(), None, path, Duration::from_secs(5));
    format!("http://127.0.0.1:{port}")
}

#[test]
fn inbox_page_lists_threads_and_review_requests_as_text() {
    let base = hub_with_inbox_cache(Some(write_inbox_cache("browser-inbox", &sample_inbox())));
    let browser = Browser::default().expect("launch/fetch Chromium");
    let tab = browser.new_tab().expect("open tab");
    navigate_and_wait_for(&tab, &format!("{base}/inbox"), "#threads .thread");

    let rows = js_json(
        &tab,
        "[...document.querySelectorAll('#threads .thread')].map(r => ({
            tag: r.tagName, href: r.getAttribute('href'), target: r.getAttribute('target'), rel: r.getAttribute('rel'),
            title: r.querySelector('.title').textContent,
            last: r.querySelector('.last').textContent,
            meta: r.querySelector('.meta').textContent,
        }))",
    );
    assert_eq!(
        rows,
        serde_json::json!([
            {"tag": "A", "href": "https://github.com/acme/widgets/pull/42", "target": "_blank", "rel": "noopener noreferrer",
             "title": "Add a frobnicator", "last": "alice commented: words from alice",
             "meta": "#42 · mentioned · 5m"},
            {"tag": "A", "href": "https://github.com/acme/widgets/pull/43", "target": "_blank", "rel": "noopener noreferrer",
             "title": r#"<img src=x onerror="window.__pwned = 1"> & <b>bold</b>"#,
             "last": "mallory reviewed: <script>window.__pwned = 2</script>",
             "meta": "#43 · yours · 2h"},
            // not a GitHub URL: shown, but not a link
            {"tag": "DIV", "href": null, "target": null, "rel": null,
             "title": "No link for this one", "last": "bob merged",
             "meta": "#44 · merged/closed · 3d"},
        ])
    );
    let reviews = js_json(
        &tab,
        "[...document.querySelectorAll('#reviews .review')].map(r => [r.getAttribute('href'),
            r.querySelector('.title').textContent, r.querySelector('.meta').textContent])",
    );
    assert_eq!(
        reviews,
        serde_json::json!([["https://github.com/acme/gadgets/pull/8", "Please <i>look</i>", "#8 · 5h"]])
    );

    // Nothing from the inbox became markup or ran.
    let injected = js_json(
        &tab,
        "[document.querySelectorAll('main img, main b, main i, main script').length, typeof window.__pwned]",
    );
    assert_eq!(injected, serde_json::json!([0, "undefined"]));

    // The counts, here and in the nav strip; hidden threads aren't anywhere.
    assert_eq!(js_string(&tab, "document.querySelector('h1').textContent"), "Inbox 3");
    assert_eq!(js_string(&tab, "document.querySelector('h2').textContent"), "Review requests 1");
    assert!(js_string(&tab, "document.getElementById('as-of').textContent").starts_with("as of "));
    assert!(!js_string(&tab, "document.body.textContent").contains("Hidden thing"));
    wait_for_js(&tab, "document.getElementById('hub-nav-inbox').textContent === 'Inbox 3 · 1 rev'");
    assert_eq!(nav_text(&tab, "hub-nav-prs"), "PRs 0");
    assert_eq!(
        js_json(&tab, "[...document.querySelectorAll('#hub-nav a.current')].map(a => a.id)"),
        serde_json::json!(["hub-nav-inbox"])
    );
    assert_eq!(js_string(&tab, "document.title"), "Inbox 3 · 1 rev · pr-loop hub");
    // no "new"/unread marking of any kind
    assert!(!js_string(&tab, "document.querySelector('main').textContent").to_lowercase().contains("unread"));
}

/// Threads (and review requests) are grouped by org, then repo, both
/// alphabetical whatever the case; rows keep their newest-first order within
/// a repo. An org with one repo gets one "org/repo" heading; with several, an
/// org heading over a heading per repo. A repo with several links gets its
/// own "open all".
#[test]
fn inbox_page_groups_by_org_then_repo_then_author() {
    let now = unix_now();
    let iso = crate::inbox::rules::iso;
    let in_repo = |id: &str, repo: &str, number: &str, author: Option<&str>, ago: u64| {
        let mut t = inbox_thread(id, number, &format!("{repo} {number}"), "mention", iso(now - ago));
        t.repo = repo.into();
        t.author = author.map(str::to_string);
        t.url = format!("https://github.com/{repo}/pull/{number}");
        t
    };
    let mut cache = sample_inbox();
    // newest first, as the inbox keeps them
    cache.threads = vec![
        in_repo("1", "zeta/solo", "1", Some("alice"), 60),
        in_repo("2", "acme/widgets", "2", Some("bob"), 120),
        in_repo("3", "Acme/apps", "3", None, 180),
        in_repo("4", "acme/widgets", "4", Some("Alice"), 240),
        in_repo("5", "beta/thing", "5", Some("carol"), 300),
        in_repo("6", "acme/widgets", "6", Some("alice"), 360),
        in_repo("7", "beta/thing", "7", None, 420),
    ];
    let base = hub_with_inbox_cache(Some(write_inbox_cache("browser-inbox-groups", &cache)));
    let browser = Browser::default().expect("launch/fetch Chromium");
    let tab = browser.new_tab().expect("open tab");
    navigate_and_wait_for(&tab, &format!("{base}/inbox"), "#threads .thread");

    // headings and rows, in page order, indented by nesting
    let outline = |section: &str| {
        js_json(
            &tab,
            &format!(
                "[...document.querySelectorAll('#{section} .head, #{section} .item')].map(n => {{
                    let depth = 0;
                    for (let p = n.parentElement; p; p = p.parentElement) if (p.classList.contains('nest')) depth++;
                    const pad = '  '.repeat(depth);
                    if (!n.classList.contains('head')) return pad + '- ' + n.querySelector('.title').textContent;
                    return pad + (n.classList.contains('top') ? '# ' : '## ')
                        + [...n.querySelectorAll('.name, .by')].map(x => (x.classList.contains('by') ? 'by ' : '') + x.textContent).join(' ')
                        + ' (' + n.querySelector('.count').textContent + ')'
                        + (n.querySelector('button') ? ' +open' : '');
                }})"
            ),
        )
    };
    assert_eq!(
        outline("threads"),
        serde_json::json!([
            "# acme (4) +open",
            "  ## apps (1)",
            "  - Acme/apps 3",
            "  ## widgets (3) +open",
            "    ## Alice (2) +open",
            "    - acme/widgets 4",
            "    - acme/widgets 6",
            "    ## bob (1)",
            "    - acme/widgets 2",
            "# beta/thing (2) +open",
            "  ## carol (1)",
            "  - beta/thing 5",
            "  ## others (1)",
            "  - beta/thing 7",
            "# zeta/solo by alice (1)",
            "- zeta/solo 1",
        ])
    );
    assert_eq!(outline("reviews"), serde_json::json!(["# acme/gadgets by carol (1)", "- Please <i>look</i>"]));
    // each heading's "open all" sits right after its count, not off at the far right
    assert_eq!(
        js_json(
            &tab,
            "[...document.querySelectorAll('#threads .head')].filter(h => h.querySelector('button')).map(h =>
                h.querySelector('button').getBoundingClientRect().left - h.querySelector('.count').getBoundingClientRect().right < 20)"
        ),
        serde_json::json!([true, true, true, true])
    );
    // the top "open all" still opens everything newest first
    assert_eq!(js_json(&tab, "threadUrls.map(u => u.split('/').pop())"), serde_json::json!(["1", "2", "3", "4", "5", "6", "7"]));

    // a group's "open all": its rows, in the order shown, from the one click
    tab.evaluate(
        "window.__opened = [];
         window.open = (url) => { window.__opened.push(url); return {}; };",
        false,
    )
    .expect("stub window.open");
    tab.evaluate("[...document.querySelectorAll('#threads .head')].find(h => h.textContent.startsWith('Alice')).querySelector('button').click()", false)
        .expect("click Alice's open all");
    wait_for_js(&tab, "window.__opened.length > 0");
    assert_eq!(
        js_json(&tab, "window.__opened"),
        serde_json::json!(["https://github.com/acme/widgets/pull/4", "https://github.com/acme/widgets/pull/6"])
    );
}

#[test]
fn inbox_page_states_empty_failing_and_not_enabled() {
    let browser = Browser::default().expect("launch/fetch Chromium");

    // Empty, and then the page notices the cache change on its own.
    let empty = crate::inbox::Cache { fetched_at: unix_now(), ..Default::default() };
    let path = write_inbox_cache("browser-inbox-empty", &empty);
    let base = hub_with_inbox_cache(Some(path.clone()));
    let tab = browser.new_tab().expect("open tab");
    navigate_and_wait_for(&tab, &format!("{base}/inbox"), "#threads .empty");
    wait_for_js(&tab, "document.querySelector('#threads .empty').textContent === 'Nothing here.'");
    assert_eq!(js_string(&tab, "document.querySelector('h2').textContent"), "Review requests 0");
    assert_eq!(
        js_json(&tab, "['open-all', 'refresh', 'error'].map(id => document.getElementById(id).hidden)"),
        serde_json::json!([true, false, true])
    );
    // no review requests: no "rev" part
    wait_for_js(&tab, "document.getElementById('hub-nav-inbox').textContent === 'Inbox 0'");

    // A failing poll: the reason, above the last good list.
    std::fs::write(crate::inbox::error_path(&path), "2026-03-01T12:01:00Z reviews: HTTP 502 <b>synthetic</b>\n").unwrap();
    std::fs::write(&path, serde_json::to_string(&sample_inbox()).unwrap()).unwrap();
    wait_for_js(&tab, "document.querySelectorAll('#threads .thread').length === 3");
    assert_eq!(
        js_string(&tab, "document.getElementById('error').textContent"),
        "⚠ 2026-03-01T12:01:00Z reviews: HTTP 502 <b>synthetic</b>"
    );
    assert_eq!(js_json(&tab, "document.getElementById('error').hidden"), serde_json::json!(false));
    wait_for_js(&tab, "document.getElementById('hub-nav-inbox').textContent === 'Inbox 3 · 1 rev ⚠'");
    tab.close(false).ok();

    // Enabled, but nothing polled yet and the poller can't run.
    let dir = crate::inbox::testutil::tempdir("browser-inbox-unpolled");
    std::fs::write(crate::inbox::error_path(&dir.join("inbox.json")), "no GitHub token\n").unwrap();
    let base = hub_with_inbox_cache(Some(dir.join("inbox.json")));
    let tab = browser.new_tab().expect("open tab");
    navigate_and_wait_for(&tab, &format!("{base}/inbox"), "#threads .empty");
    wait_for_js(&tab, "document.querySelector('#threads .empty').textContent === 'No inbox yet.'");
    assert_eq!(js_string(&tab, "document.getElementById('error').textContent"), "⚠ no GitHub token");
    assert_eq!(js_json(&tab, "document.getElementById('reviews-section').hidden"), serde_json::json!(true));
    tab.close(false).ok();

    // Not enabled: the page says how to turn it on, and the nav has no link.
    let base = hub_with_inbox_cache(None);
    let tab = browser.new_tab().expect("open tab");
    navigate_and_wait_for(&tab, &format!("{base}/inbox"), "#threads .empty");
    wait_for_js(&tab, "document.querySelector('#threads .empty').textContent.includes('isn’t keeping an inbox')");
    assert!(js_string(&tab, "document.querySelector('#threads .empty').textContent").contains("enabled = true under [inbox]"));
    assert_eq!(
        js_json(&tab, "['open-all', 'refresh', 'reviews-section'].map(id => document.getElementById(id).hidden)"),
        serde_json::json!([true, true, true])
    );
    wait_for_js(&tab, "document.getElementById('hub-nav-prs').textContent === 'PRs 0'");
    assert_eq!(js_json(&tab, "document.getElementById('hub-nav-inbox').hidden"), serde_json::json!(true));
}

#[test]
fn nav_strip_shows_counts_on_root_and_pr_pages() {
    let tracker = idle_tracker_for_test("acme", "widgets", 1);
    *tracker.state.lock().unwrap() = State {
        pr: Some(PrDto {
            owner: "acme".to_string(),
            repo: "widgets".to_string(),
            pr_number: 1,
            title: Some("Test PR".to_string()),
            url: None,
            state: "open",
            is_draft: false,
            is_in_merge_queue: false,
        }),
        last_fetched_at: Some("2024-01-01T00:00:00Z".to_string()),
        ..Default::default()
    };
    let path = write_inbox_cache("browser-nav", &sample_inbox());
    let port = crate::hub::serve_test_hub(vec![tracker], None, Some(path.clone()), Duration::from_secs(5));
    let base = format!("http://127.0.0.1:{port}");
    let browser = Browser::default().expect("launch/fetch Chromium");
    let links = "[...document.querySelectorAll('#hub-nav a')].map(a => [a.getAttribute('href'), a.textContent, a.className])";

    // The root page (chooser variant).
    let tab = browser.new_tab().expect("open tab");
    navigate_and_wait_for(&tab, &format!("{base}/"), ".peer");
    wait_for_js(&tab, "document.getElementById('hub-nav-inbox').textContent === 'Inbox 3 · 1 rev'");
    assert_eq!(js_json(&tab, links), serde_json::json!([["/", "PRs 1", "current"], ["/inbox", "Inbox 3 · 1 rev", ""]]));
    assert!(tab.find_element("#restart").is_ok(), "the root page keeps its restart button");
    tab.close(false).ok();

    // A PR page: the strip sits above the page's own header, which is intact.
    let tab = browser.new_tab().expect("open tab");
    navigate_and_wait_for(&tab, &format!("{base}/pr/acme/widgets/1/"), ".pr-status");
    wait_for_js(&tab, "document.getElementById('hub-nav-inbox').textContent === 'Inbox 3 · 1 rev'");
    assert_eq!(js_json(&tab, links), serde_json::json!([["/", "PRs 1", ""], ["/inbox", "Inbox 3 · 1 rev", ""]]));
    assert!(js_string(&tab, "document.querySelector('#header h1').textContent").contains("acme/widgets #1"));
    assert!(tab.find_element("#header .sync-btn").is_ok(), "the PR header keeps its sync button");
    assert_eq!(
        js_json(
            &tab,
            "document.getElementById('hub-nav').getBoundingClientRect().bottom
               <= document.getElementById('header').getBoundingClientRect().top"
        ),
        serde_json::json!(true)
    );

    // The counts follow the inbox without a reload.
    let mut fewer = sample_inbox();
    fewer.threads.truncate(1);
    fewer.reviews.clear();
    std::fs::write(&path, serde_json::to_string(&fewer).unwrap()).unwrap();
    wait_for_js(&tab, "document.getElementById('hub-nav-inbox').textContent === 'Inbox 1'");
    tab.close(false).ok();

    // The root page with no PRs (none variant), on a hub without an inbox.
    let base = hub_with_inbox_cache(None);
    let tab = browser.new_tab().expect("open tab");
    navigate_and_wait_for(&tab, &format!("{base}/"), "#hub-nav");
    wait_for_js(&tab, "document.getElementById('hub-nav-prs').textContent === 'PRs 0'");
    assert_eq!(js_json(&tab, "document.getElementById('hub-nav-inbox').hidden"), serde_json::json!(true));
    assert!(js_string(&tab, "document.querySelector('h1').textContent").contains("No recently-active PRs"));
}

/// Headless Chrome can't show whether real tabs would open, so `window.open`
/// is replaced with a recorder: what matters is that every thread link (and
/// only those) is opened synchronously from the one click, and that a browser
/// refusing some of them is reported.
#[test]
fn open_all_opens_every_thread_link_in_one_click() {
    let base = hub_with_inbox_cache(Some(write_inbox_cache("browser-open-all", &sample_inbox())));
    let browser = Browser::default().expect("launch/fetch Chromium");
    let tab = browser.new_tab().expect("open tab");
    navigate_and_wait_for(&tab, &format!("{base}/inbox"), "#threads .thread");

    tab.evaluate(
        "window.__opened = []; window.__allow = true;
         window.open = (url, target) => { window.__opened.push([url, target, window.__inClick === true]);
                                          return window.__allow ? {} : null; };
         document.getElementById('open-all').addEventListener('click', () => { window.__inClick = true; }, true);
         document.getElementById('open-all').addEventListener('click', () => { window.__inClick = false; });",
        false,
    )
    .expect("stub window.open");
    tab.find_element("#open-all").expect("open all").click().expect("click");
    wait_for_js(&tab, "window.__opened.length > 0");
    // the two GitHub links (not the javascript: one, not the review request),
    // each opened before the click handler returned
    assert_eq!(
        js_json(&tab, "window.__opened"),
        serde_json::json!([
            ["https://github.com/acme/widgets/pull/42", "_blank", true],
            ["https://github.com/acme/widgets/pull/43", "_blank", true],
        ])
    );
    assert_eq!(js_json(&tab, "document.getElementById('notice').hidden"), serde_json::json!(true));

    // A pop-up blocker: say what happened.
    tab.evaluate("window.__opened = []; window.__allow = false;", false).expect("evaluate");
    tab.find_element("#open-all").expect("open all").click().expect("click");
    wait_for_js(&tab, "!document.getElementById('notice').hidden");
    assert_eq!(
        js_string(&tab, "document.getElementById('notice').textContent"),
        "⚠ Your browser blocked 2 of 2 tabs. Allow pop-ups for this page, then try again."
    );
}

/// The inbox page's restart / reload pill, driven by `/api/hub`. `fetch` is
/// stubbed for `/api/hub` (to play a rebuilt or restarted hub) and for
/// `/api/restart` (which would otherwise re-exec the test process).
#[test]
fn inbox_page_offers_restart_and_reload() {
    let base = hub_with_inbox_cache(Some(write_inbox_cache("browser-hub-pill", &sample_inbox())));
    let browser = Browser::default().expect("launch/fetch Chromium");
    let tab = browser.new_tab().expect("open tab");
    navigate_and_wait_for(&tab, &format!("{base}/inbox"), "#threads .thread");
    // the real hub: no rebuild, same run as served the page
    wait_for_js(&tab, "firstInstance === 'test-instance'");
    assert_eq!(js_json(&tab, "document.getElementById('hub-pill').hidden"), serde_json::json!(true));

    tab.evaluate(
        "window.__hub = {updateAvailable: false, instance: 'test-instance'}; window.__posts = [];
         const realFetch = window.fetch;
         window.fetch = (url, opts) => {
           if (url === '/api/hub') return Promise.resolve(new Response(JSON.stringify(window.__hub)));
           if (url === '/api/restart') {
             window.__posts.push([url, opts.method, opts.headers['X-Pr-Loop']]);
             window.__hub = {updateAvailable: false, instance: 'after-restart'};
             return Promise.resolve(new Response('{}'));
           }
           return realFetch(url, opts);
         };",
        false,
    )
    .expect("stub fetch");
    let pill = |tab: &Tab| js_json(tab, "(p => [p.hidden, p.textContent])(document.getElementById('hub-pill'))");

    // restarted since the page loaded (by someone else): offer a reload
    tab.evaluate("window.__hub.instance = 'elsewhere'; checkHub();", false).expect("evaluate");
    wait_for_js(&tab, "!document.getElementById('hub-pill').hidden");
    assert_eq!(pill(&tab), serde_json::json!([false, "pr-loop restarted — reload page"]));

    // rebuilt: offer the restart, which wins over the reload
    tab.evaluate("window.__hub.updateAvailable = true; checkHub();", false).expect("evaluate");
    wait_for_js(&tab, "document.getElementById('hub-pill').textContent.includes('updated')");
    assert_eq!(pill(&tab), serde_json::json!([false, "pr-loop updated — restart"]));

    // clicking restarts the hub, waits for the new one, and reloads the page
    // (it waits at least half a second before reloading, time enough to look)
    tab.evaluate("window.__notReloaded = true;", false).expect("evaluate");
    tab.find_element("#hub-pill").expect("pill").click().expect("click");
    wait_for_js(&tab, "window.__posts.length > 0");
    assert_eq!(js_json(&tab, "window.__posts"), serde_json::json!([["/api/restart", "POST", "1"]]));
    assert_eq!(pill(&tab), serde_json::json!([false, "Restarting…"]));
    wait_for_js(&tab, "window.__notReloaded !== true");
    tab.wait_for_element("#threads .thread").expect("page came back");
}

/// The refresh button has the hub poll (here, a real poller thread on the
/// fake GitHub) and then draws what it found.
#[test]
fn refresh_button_polls_and_shows_the_result() {
    let dir = crate::inbox::testutil::tempdir("browser-refresh");
    let settings = crate::inbox::poller::Settings {
        bots: crate::inbox::rules::BotRules::new(&[], None).unwrap(),
        participation_days: 30,
        cache_path: dir.join("inbox.json"),
    };
    // GitHub is failing when the hub starts, so there's no inbox yet (and no
    // recent good poll for a refresh to be satisfied with).
    let github = Arc::new(crate::inbox::client::fake::FakeInboxClient::new());
    github.with(|s| s.failing.insert("reviews".into()));
    let handle = Arc::new(crate::inbox::poller::RefreshHandle::default());
    {
        let handle = Arc::clone(&handle);
        let github = Arc::clone(&github);
        thread::spawn(move || crate::inbox::poller::run(github, settings, handle));
    }
    let port = crate::hub::serve_test_hub(Vec::new(), Some(handle), Some(dir.join("inbox.json")), Duration::from_secs(30));
    let base = format!("http://127.0.0.1:{port}");

    let browser = Browser::default().expect("launch/fetch Chromium");
    let tab = browser.new_tab().expect("open tab");
    navigate_and_wait_for(&tab, &format!("{base}/inbox"), "#threads .empty");
    wait_for_js(&tab, "document.getElementById('error').textContent.includes('reviews: HTTP 502 synthetic failure')");
    assert_eq!(js_string(&tab, "document.querySelector('#threads .empty').textContent"), "No inbox yet.");

    // GitHub recovers, with a review request waiting.
    github.with(|s| {
        s.failing.clear();
        s.reviews.push(serde_json::json!({
            "number": 8, "title": "Please look", "url": "https://github.com/acme/widgets/pull/8",
            "updatedAt": crate::inbox::rules::iso(unix_now() - 7200), "author": {"login": "alice"},
            "repository": {"nameWithOwner": "acme/widgets"},
            "reviewRequests": {"nodes": [{"asCodeOwner": false, "requestedReviewer": {"login": "me"}}]}
        }));
    });
    // Watch the button while the refresh is in flight.
    tab.evaluate(
        "window.__labels = [];
         new MutationObserver(() => {
           const b = document.getElementById('refresh');
           window.__labels.push(`${b.textContent}/${b.disabled}`);
         }).observe(document.getElementById('refresh'), { attributes: true, childList: true, characterData: true, subtree: true });",
        false,
    )
    .expect("observe");
    tab.find_element("#refresh").expect("refresh").click().expect("click");

    wait_for_js(&tab, "document.querySelectorAll('#reviews .review').length === 1");
    assert_eq!(
        js_string(&tab, "document.querySelector('#reviews .review').textContent"),
        "Please look#8 · 2h"
    );
    assert_eq!(js_string(&tab, "document.querySelector('#threads .empty').textContent"), "Nothing here.");
    assert_eq!(js_json(&tab, "document.getElementById('error').hidden"), serde_json::json!(true));
    wait_for_js(&tab, "document.getElementById('refresh').textContent === 'refresh' && !document.getElementById('refresh').disabled");
    let labels = js_json(&tab, "window.__labels");
    assert!(
        labels.as_array().unwrap().contains(&serde_json::json!("refreshing…/true")),
        "the button should show progress while the hub polls: {labels}"
    );
    assert_eq!(js_json(&tab, "document.getElementById('notice').hidden"), serde_json::json!(true));
    wait_for_js(&tab, "document.getElementById('hub-nav-inbox').textContent === 'Inbox 0 · 1 rev'");
}

// -- The checks the hub makes on every request (see hub_guard.rs) -------------

/// The sync button's POST carries the header the hub requires, so it still
/// gets through the checks and pokes the tracker.
#[test]
fn sync_button_still_pokes_through_the_request_checks() {
    let (base, shared) = start_test_server_with_shared_state(State {
        pr: Some(pr_dto("open", false, false)),
        last_fetched_at: Some("2024-01-01T00:00:00Z".to_string()),
        ..Default::default()
    });
    let browser = Browser::default().expect("launch/fetch Chromium");
    let tab = browser.new_tab().expect("open tab");
    let button = navigate_and_wait_for(&tab, &base, ".sync-btn");
    assert!(!shared.has_pending_poke());
    button.click().expect("click sync");
    for _ in 0..100 {
        if shared.has_pending_poke() {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("the sync button's POST never reached the tracker");
}

/// The root page's restart button sends the header too. The page's `fetch`
/// is replaced with a recorder, so nothing is actually restarted.
#[test]
fn root_restart_button_sends_the_marker_header() {
    let port = crate::hub::serve_test_hub(Vec::new(), None, None, Duration::from_secs(5));
    let browser = Browser::default().expect("launch/fetch Chromium");
    let tab = browser.new_tab().expect("open tab");
    navigate_and_wait_for(&tab, &format!("http://127.0.0.1:{port}/"), "#restart");
    // sessionStorage, because the page reloads itself once "restarted"
    tab.evaluate(
        "window.fetch = async (url, init) => {
           const calls = JSON.parse(sessionStorage.getItem('calls') || '[]');
           calls.push({ url: String(url), init: init || {} });
           sessionStorage.setItem('calls', JSON.stringify(calls));
           return { ok: true, status: 200 };
         };",
        false,
    )
    .expect("replace fetch");
    tab.find_element("#restart").expect("restart").click().expect("click");
    wait_for_js(&tab, "JSON.parse(sessionStorage.getItem('calls') || '[]').some((c) => c.url === '/api/restart')");
    let calls = js_json(&tab, "JSON.parse(sessionStorage.getItem('calls'))");
    let restart = calls.as_array().unwrap().iter().find(|c| c["url"] == "/api/restart").unwrap();
    assert_eq!(restart["init"]["method"], "POST");
    assert_eq!(restart["init"]["headers"]["X-Pr-Loop"], "1");
}

/// A page with nothing on it, served from its own port: some other site.
fn start_other_site() -> u16 {
    let server = tiny_http::Server::http("127.0.0.1:0").expect("other site");
    let port = server.server_addr().to_ip().unwrap().port();
    thread::spawn(move || {
        for request in server.incoming_requests() {
            let page = tiny_http::Response::from_string("<!doctype html><title>elsewhere</title><p id=\"here\">elsewhere</p>")
                .with_header(content_type("text/html; charset=utf-8"));
            let _ = request.respond(page);
        }
    });
    port
}

/// What a page can do to the hub with `fetch` and `<img>`, as JSON: for each
/// attempt, `sent:<response type>:<status>` or `error:<name>`.
fn attempts_js(hub: &str) -> String {
    format!(
        r#"(async () => {{
  const hub = '{hub}';
  const poke = hub + '/pr/acme/widgets/7/api/poke';
  const out = {{}};
  const attempt = async (name, send) => {{
    try {{ const r = await send(); out[name] = `sent:${{r.type}}:${{r.status}}`; }}
    catch (e) {{ out[name] = `error:${{e.name}}`; }}
  }};
  await attempt('marked', () => fetch(poke, {{ method: 'POST', headers: {{ 'X-Pr-Loop': '1' }} }}));
  await attempt('markedJson', () => fetch(poke, {{ method: 'POST', headers: {{ 'X-Pr-Loop': '1', 'Content-Type': 'application/json' }}, body: '{{}}' }}));
  await attempt('simple', () => fetch(poke, {{ method: 'POST', mode: 'no-cors', body: '{{}}' }}));
  await attempt('form', () => fetch(poke, {{ method: 'POST', mode: 'no-cors', headers: {{ 'Content-Type': 'application/x-www-form-urlencoded' }}, body: 'a=b' }}));
  await attempt('del', () => fetch(hub + '/pr/acme/widgets/7/api/commits/abc/reword', {{ method: 'DELETE' }}));
  await attempt('readInbox', () => fetch(hub + '/api/inbox'));
  await attempt('readState', () => fetch(hub + '/pr/acme/widgets/7/api/state'));
  await attempt('readOpaque', () => fetch(hub + '/api/inbox', {{ mode: 'no-cors' }}));
  out.img = await new Promise((done) => {{
    const img = new Image();
    img.onload = () => done('loaded');
    img.onerror = () => done('error');
    img.src = hub + '/pr/acme/widgets/99/';
  }});
  return JSON.stringify(out);
}})()"#
    )
}

fn run_attempts(tab: &Tab, hub: &str) -> serde_json::Value {
    match tab.evaluate(&attempts_js(hub), true).expect("evaluate").value {
        Some(serde_json::Value::String(s)) => serde_json::from_str(&s).expect("JSON"),
        other => panic!("attempts gave {other:?}"),
    }
}

/// A page on another origin can't make the hub do anything, read anything
/// from it, or start it tracking a PR; the hub's own pages still can.
#[test]
fn pages_on_other_origins_cannot_act_on_or_read_the_hub() {
    let tracker = idle_tracker_for_test("acme", "widgets", 7);
    let cache = write_inbox_cache("browser-cross-origin", &sample_inbox());
    let port = crate::hub::serve_test_hub(vec![Arc::clone(&tracker)], None, Some(cache), Duration::from_secs(5));
    let hub = format!("http://127.0.0.1:{port}");
    let tracked = || -> u64 {
        let nav: serde_json::Value = reqwest::blocking::get(format!("{hub}/api/nav")).unwrap().json().unwrap();
        nav["prs"].as_u64().unwrap()
    };
    let other = start_other_site();

    let browser = Browser::default().expect("launch/fetch Chromium");
    let tab = browser.new_tab().expect("open tab");
    // Another port on the same address is "same-site" to the browser;
    // another name is "cross-site". Neither is the hub.
    for elsewhere in [format!("http://127.0.0.1:{other}/"), format!("http://localhost:{other}/")] {
        navigate_and_wait_for(&tab, &elsewhere, "#here");
        let got = run_attempts(&tab, &hub);
        // With the header the hub requires, the browser asks first (a
        // preflight), is refused, and never sends the POST. Same for DELETE.
        assert_eq!(got["marked"], "error:TypeError", "{elsewhere}: {got}");
        assert_eq!(got["markedJson"], "error:TypeError", "{elsewhere}: {got}");
        assert_eq!(got["del"], "error:TypeError", "{elsewhere}: {got}");
        // Without it the POST is sent (the page can't see what came back),
        // and the hub refuses it.
        assert_eq!(got["simple"], "sent:opaque:0", "{elsewhere}: {got}");
        assert_eq!(got["form"], "sent:opaque:0", "{elsewhere}: {got}");
        // Nothing can be read.
        assert_eq!(got["readInbox"], "error:TypeError", "{elsewhere}: {got}");
        assert_eq!(got["readState"], "error:TypeError", "{elsewhere}: {got}");
        assert_eq!(got["readOpaque"], "sent:opaque:0", "{elsewhere}: {got}");
        assert_eq!(got["img"], "error", "{elsewhere}: {got}");

        assert!(!tracker.has_pending_poke(), "{elsewhere}");
        // the <img> didn't start the hub tracking the PR it named
        assert_eq!(tracked(), 1, "{elsewhere}");
    }

    // The very same requests from one of the hub's own pages.
    navigate_and_wait_for(&tab, &format!("{hub}/"), "#restart");
    let got = run_attempts(&tab, &hub);
    assert_eq!(got["marked"], "sent:basic:200", "{got}");
    assert!(tracker.has_pending_poke());
    assert_eq!(got["readInbox"], "sent:basic:200", "{got}");
    assert_eq!(got["readState"], "sent:basic:200", "{got}");
    // still refused without the header, wherever it's from
    assert_eq!(got["simple"], "sent:basic:403", "{got}");
    assert_eq!(got["form"], "sent:basic:403", "{got}");
    // (visiting a PR's page is how a browser starts the hub tracking it)
    assert_eq!(tracked(), 2);
}
