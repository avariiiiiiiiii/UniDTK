//! Exercise the real Telegram view, its handlers, and Rune layout on synthetic data only.
//! No desktop window, TDLib, real chats, clipboard, or inspector listener are opened.

use super::{model, Telegram, WIDGET};
use rune::el::El;
use rune::runtime::{Cx, Env};
use rune::{App, AppSpec, PointerButton, Runtime};
use serde_json::{json, Value};
use unidtk_ui::widget::Placement;
use unidtk_ui::{widget::WidgetType, Host};

const CANVAS: (f32, f32) = (884.0, 704.0);
const ID: &str = "telegram";
const BODY: &str = "Синтетический текст для выделения, с emoji 🔔 и длинным хвостом.";
static TYPES: &[&WidgetType] = &[&WIDGET];

fn fixture(loading: bool, dark: bool) -> Host {
    // The player door gates against the real machine cache root; keep these
    // visual tests hermetic on machines that never ran the app (CI runners).
    super::player::ensure_cache_root_exists();
    let widget = Telegram::default();
    {
        let mut m = widget.model.borrow_mut();
        m.authorized = true;
        m.auth_state = "Ready".into();
        m.active_account_id = "fixture-account".into();
        m.my_user_id = Some("101".into());
        m.open_chat = Some("101".into());
        m.open_title = "Fixture: saved messages".into();
        m.can_post = Some(true);
        m.chats = [
            json!({"id":"101","title":"Fixture: saved messages","kind":"private","initials":"S"}),
            json!({"id":"102","title":"Мастерская","kind":"supergroup","initials":"C",
                "isForum":true,"unread":4,"memberCount":19,"preview":"Как собрать прототип?"}),
        ]
        .iter()
        .map(|j| model::chat_of(j).unwrap())
        .collect();
        if loading {
            m.loading_messages = true;
        } else {
            m.take_messages(&history());
        }
    }
    let theme = if dark {
        Value::Null
    } else {
        json!({"id":"sea-glass","schemaVersion":4})
    };
    Host::widget_fixture(TYPES, Box::new(widget), CANVAS, theme).unwrap()
}

fn history() -> Value {
    json!([
        {"id":"1","from":"fixture-bot","canBeSaved":true,"text":BODY,"time":"1767438000"},
        {"id":"2","from":"me","canBeSaved":true,"text":"Посмотрю вечером","time":"1767438240",
            "isEdited":true,"reactionItems":[{"emoji":"👍","count":2,"chosen":true}]},
        {"id":"3","from":"fixture-bot","canBeSaved":true,"text":"Макет обложки","time":"1767524400",
            "attachmentKind":"photo","attachmentFileId":12,"attachmentWidth":1280,"attachmentHeight":720}
    ])
}

fn view(host: &Host, _: &mut Cx<Host>) -> El {
    host.widget_fixture_view(ID, 1.0, true)
}

fn opening(host: &Host, _: &mut Cx<Host>) -> El {
    host.widget_fixture_view(ID, 0.18, true)
}

fn runtime(host: Host, view: fn(&Host, &mut Cx<Host>) -> El) -> Runtime<Host> {
    rune::ensure_headless_hooks();
    let mut rt = Runtime::new(host, view, CANVAS, Env::new(true, 1.25));
    advance(&mut rt);
    rt
}

fn advance(rt: &mut Runtime<Host>) {
    for _ in 0..4 {
        rt.frame(1.0 / 60.0);
    }
}

fn rect(rt: &Runtime<Host>, key: &str) -> [f32; 4] {
    rt.presented(key)
        .unwrap_or_else(|| {
            let elements = rt.elements();
            let keys: Vec<&str> = elements.iter().filter_map(|e| e.key.as_deref()).collect();
            panic!("missing Rune layout element {key}; keyed elements present: {keys:?}")
        })
        .0
}

fn assert_same_rect(a: [f32; 4], b: [f32; 4]) {
    assert!(
        a.into_iter().zip(b).all(|(x, y)| (x - y).abs() <= 1.0),
        "{a:?} vs {b:?}"
    );
}

fn point(rt: &Runtime<Host>, key: &str) -> (f32, f32) {
    rt.find(key)
        .unwrap_or_else(|| panic!("missing Rune pointer target {key}"))
}

fn click(rt: &mut Runtime<Host>, (x, y): (f32, f32), button: PointerButton) {
    rt.pointer_move(x, y);
    rt.button_down(x, y, button);
    rt.button_up(x, y, button);
    advance(rt);
}

fn within(outer: [f32; 4], inner: [f32; 4]) -> bool {
    inner[0] >= outer[0] - 1.0
        && inner[1] >= outer[1] - 1.0
        && inner[0] + inner[2] <= outer[0] + outer[2] + 1.0
        && inner[1] + inner[3] <= outer[1] + outer[3] + 1.0
}

#[test]
fn initial_history_keeps_the_viewport_during_opening_and_on_publication() {
    let early = runtime(fixture(false, true), opening);
    let mut loaded = runtime(fixture(true, true), view);
    let before = rect(&loaded, "telegram-thread-scroll");
    let panel_before = rect(&loaded, "telegram-panel-root");
    assert!(loaded.find("telegram-message:1").is_none());
    loaded.update(|host, _| {
        host.widget_fixture_state::<Telegram>(ID)
            .model
            .borrow_mut()
            .merge_initial_history(&history());
    });
    advance(&mut loaded);
    let after = rect(&loaded, "telegram-thread-scroll");
    assert_same_rect(panel_before, rect(&loaded, "telegram-panel-root"));
    assert_same_rect(before, after);
    assert_same_rect(rect(&early, "telegram-thread-scroll"), after);
    assert!(within(after, rect(&loaded, "telegram-message:1")));
    assert!(loaded.find("telegram-text:1").is_some());
    assert!(loaded.find("telegram-media:3").is_some());
}

#[test]
fn secondary_menu_anchors_to_pointer_inside_shifted_window_panel() {
    for (row, key) in [
        ("telegram-chat:102", "telegram-chat-menu"),
        ("telegram-message:1", "telegram-message-menu"),
    ] {
        let mut rt = runtime(fixture(false, true), view);
        let panel = rect(&rt, "telegram-panel-root");
        assert!(
            panel[0] > 8.0 || panel[1] > 8.0,
            "test requires a translated surface"
        );
        let p = point(&rt, row);
        click(&mut rt, p, PointerButton::Secondary);
        let menu = rect(&rt, key);
        assert!(
            within(panel, menu),
            "{key} leaves shifted panel: {panel:?} / {menu:?}"
        );
        let edge_distance =
            |point: f32, start: f32, size: f32| (start - point).max(point - start - size).max(0.0);
        let dx = edge_distance(p.0, menu[0], menu[2]);
        let dy = edge_distance(p.1, menu[1], menu[3]);
        assert!(
            dx <= 24.0 && dy <= 24.0,
            "{key} is detached from pointer ({dx},{dy})"
        );
    }
}

#[test]
fn dragging_inside_rich_message_selects_only_a_substring() {
    let mut rt = runtime(fixture(false, true), view);
    let [x, y, w, h] = rect(&rt, "telegram-text:1");
    assert!(w > 60.0 && h > 8.0);
    let y = y + 7.0;
    rt.pointer_down(x + 2.0, y);
    rt.pointer_move(x + 41.0, y);
    rt.pointer_move(x + 68.0, y);
    rt.pointer_up(x + 68.0, y);
    advance(&mut rt);
    let sel = rt
        .selection()
        .expect("a text drag must select part of the bubble");
    assert_eq!(
        sel.texts().iter().filter(|part| part.is_selected()).count(),
        1
    );
    let selected = sel.text().trim();
    assert!(!selected.is_empty() && selected.len() < BODY.len() && BODY.contains(selected));
    let expected = selected.to_owned();
    click(&mut rt, (x + 23.0, y), PointerButton::Secondary);
    let widget = rt.state.widget_fixture_state::<Telegram>(ID);
    assert_eq!(
        widget.menu_anchor.selected_for("1").map(str::trim),
        Some(expected.as_str())
    );
    assert!(rt.find("telegram-message-copy").is_some());
}

#[test]
fn destructive_actions_stay_hidden_until_scoped_rights_and_require_a_second_click() {
    let mut rt = runtime(fixture(false, true), view);
    let p = point(&rt, "telegram-message:2");
    click(&mut rt, p, PointerButton::Secondary);
    assert!(rt.find("telegram-delete-everyone").is_none());
    rt.update(|host, _| {
        host.widget_fixture_state::<Telegram>(ID).interaction.fixture_rights("2", json!({
            "can_be_deleted_for_all_users":true, "can_be_forwarded":true,
            "can_be_copied":true, "can_be_edited":true, "can_be_replied":true, "can_be_pinned":true
        }));
    });
    advance(&mut rt);
    assert!(rt.find("telegram-delete-self").is_none());
    assert!(rt.find("telegram-message-edit").is_some());
    let panel = rect(&rt, "telegram-panel-root");
    assert!(within(panel, rect(&rt, "telegram-message-menu")));
    let delete = point(&rt, "telegram-delete-everyone");
    click(&mut rt, delete, PointerButton::Primary);
    assert!(rt.find("telegram-confirm").is_some());
    let widget = rt.state.widget_fixture_state::<Telegram>(ID);
    assert!(matches!(
        widget.model.borrow().confirm,
        Some(model::ConfirmAction::Delete { revoke: true, .. })
    ));
    assert!(widget.model.borrow().message("2").is_some());
    assert!(!widget.busy);
}

#[test]
fn late_pin_connection_and_read_only_rights_do_not_resize_history() {
    let mut rt = runtime(fixture(false, true), view);
    let initial = rect(&rt, "telegram-thread-scroll");
    let first = rect(&rt, "telegram-message:1");
    for state in ["connecting", "ready"] {
        rt.update(|host, _| {
            let mut m = host.widget_fixture_state::<Telegram>(ID).model.borrow_mut();
            m.connection = state.into();
            m.can_post = Some(false);
            m.pinned = m.messages.first().cloned();
        });
        advance(&mut rt);
        assert_same_rect(initial, rect(&rt, "telegram-thread-scroll"));
        assert_same_rect(first, rect(&rt, "telegram-message:1"));
    }
    assert!(rt.find("telegram-pin-bar").is_some());
    rt.update(|host, _| {
        host.widget_fixture_state::<Telegram>(ID)
            .model
            .borrow_mut()
            .error = Some("Сеть недоступна".into());
    });
    advance(&mut rt);
    assert_same_rect(initial, rect(&rt, "telegram-thread-scroll"));
    assert_same_rect(first, rect(&rt, "telegram-message:1"));
    let error = point(&rt, "telegram-error-banner");
    click(&mut rt, error, PointerButton::Primary);
    assert!(rt.find("telegram-error-banner").is_none());
    assert!(rt.find("telegram-pin-bar").is_some());
    assert_same_rect(first, rect(&rt, "telegram-message:1"));
}

#[test]
fn decoding_an_image_keeps_its_reserved_geometry() {
    struct TempImage {
        dir: std::path::PathBuf,
        path: std::path::PathBuf,
    }
    impl Drop for TempImage {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
            let _ = std::fs::remove_dir(&self.dir);
        }
    }
    let dir = std::env::temp_dir().join(format!(
        "unidtk-telegram-visual-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    ));
    std::fs::create_dir(&dir).unwrap();
    let tmp = TempImage {
        path: dir.join("fixture.png"),
        dir,
    };
    rune::render::write_png(&tmp.path, 16, 9, &vec![220; 16 * 9 * 4]).unwrap();

    let mut rt = runtime(fixture(false, true), view);
    let watch = [
        "telegram-thread-scroll",
        "telegram-message:1",
        "telegram-media:3",
    ];
    let placeholders = watch.map(|key| rect(&rt, key));
    let image = rt.state.widget_fixture_decode(&tmp.path, 320.0);
    image.wait().expect("synthetic image must decode");
    rt.update(|host, _| {
        let widget = host.widget_fixture_state::<Telegram>(ID);
        let mut m = widget.model.borrow_mut();
        m.messages
            .iter_mut()
            .find(|msg| msg.id == "3")
            .unwrap()
            .attachment_path = Some(tmp.path.to_string_lossy().into_owned());
        m.revision += 1;
    });
    advance(&mut rt);
    for (key, before) in watch.into_iter().zip(placeholders) {
        assert_same_rect(before, rect(&rt, key));
    }
}

fn topics(host: &mut Host) {
    let widget = host.widget_fixture_state::<Telegram>(ID);
    let mut m = widget.model.borrow_mut();
    m.open_chat = Some("102".into());
    m.open_title = "Мастерская".into();
    m.show_topics = true;
    m.topics = vec![
        model::ForumTopic {
            thread_id: 77,
            subchat_id: None,
            is_forum: false,
            closed: false,
            pinned: false,
            latest: None,
            name: "Вопросы по проекту".into(),
            unread: 3,
            preview: "Как собрать прототип?".into(),
        },
        model::ForumTopic {
            thread_id: 0,
            subchat_id: Some("103".into()),
            is_forum: false,
            closed: false,
            pinned: false,
            latest: None,
            name: "Новости команды".into(),
            unread: 1,
            preview: "Связанный канал".into(),
        },
    ];
    m.revision += 1;
}

#[test]
fn forum_and_linked_community_rows_replace_only_the_history_pane() {
    let mut rt = runtime(fixture(false, false), view);
    let sidebar = rect(&rt, "telegram-sidebar");
    let header = rect(&rt, "telegram-header");
    rt.update(|host, _| topics(host));
    advance(&mut rt);
    assert_same_rect(sidebar, rect(&rt, "telegram-sidebar"));
    assert_same_rect(header, rect(&rt, "telegram-header"));
    assert!(rt.find("telegram-thread-scroll").is_none());
    assert!(rt.find("telegram-topics-scroll").is_some());
    for name in ["Вопросы по проекту", "Новости команды"] {
        assert!(rt
            .elements()
            .iter()
            .any(|e| !e.exiting && e.text.as_deref() == Some(name)));
    }
}

#[test]
fn older_history_and_new_incoming_do_not_move_a_scrolled_variable_height_row() {
    fn page(start: u32, stop: u32) -> Value {
        Value::Array((start..stop).map(|id| {
            let text = if id % 4 == 0 { BODY.repeat(4) } else { format!("Fixture {id}") };
            json!({"id":id.to_string(),"from":"fixture-bot","text":text,"time":"1767438000","canBeSaved":true})
        }).collect())
    }
    let mut rt = runtime(fixture(true, true), view);
    rt.update(|host, _| {
        host.widget_fixture_state::<Telegram>(ID)
            .model
            .borrow_mut()
            .take_messages(&page(100, 145));
    });
    advance(&mut rt);
    rt.update(|_, tx| tx.scroll_center_in_instant("telegram-thread-scroll", "118"));
    advance(&mut rt);
    let at = rect(&rt, "telegram-message:118");
    assert!(within(rect(&rt, "telegram-thread-scroll"), at));
    rt.update(|host, _| {
        let mut m = host.widget_fixture_state::<Telegram>(ID).model.borrow_mut();
        m.prepend_older_messages(&page(60, 100));
    });
    advance(&mut rt);
    assert_same_rect(at, rect(&rt, "telegram-message:118"));
    rt.update(|host, _| {
        host.widget_fixture_state::<Telegram>(ID)
            .model
            .borrow_mut()
            .push_message(
                &json!({"id":"145","from":"fixture-bot","text":BODY,"time":"1767438000"}),
            );
    });
    advance(&mut rt);
    assert_same_rect(at, rect(&rt, "telegram-message:118"));
}

#[test]
fn protected_text_and_concealed_spoilers_do_not_leak_to_selection() {
    for protected in [false, true] {
        let mut host = fixture(false, true);
        {
            let mut m = host.widget_fixture_state::<Telegram>(ID).model.borrow_mut();
            if protected {
                m.chats[0].protected = true;
            } else {
                m.messages[0].entities =
                    Some(vec![json!({"kind":"spoiler","offset":0,"length":10})]);
            }
        }
        let mut rt = runtime(host, view);
        let [x, y, _, _] = rect(&rt, "telegram-text:1");
        rt.pointer_down(x + 2.0, y + 7.0);
        rt.pointer_move(x + 57.0, y + 7.0);
        rt.pointer_up(x + 57.0, y + 7.0);
        advance(&mut rt);
        assert!(rt.selection().is_none_or(|sel| sel.text().is_empty()));
        let target = point(&rt, "telegram-message:1");
        click(&mut rt, target, PointerButton::Secondary);
        assert!(rt.find("telegram-message-copy").is_none());
    }
}

#[test]
fn right_click_on_an_album_tile_uses_the_tile_not_the_first_caption() {
    let mut host = fixture(false, true);
    host.widget_fixture_state::<Telegram>(ID).model.borrow_mut().take_messages(&json!([
        {"id":"11","from":"peer","text":"First","canBeSaved":true,"mediaAlbumId":"8","attachmentKind":"photo"},
        {"id":"12","from":"peer","text":"Second","canBeSaved":true,"mediaAlbumId":"8","attachmentKind":"photo"}
    ]));
    let mut rt = runtime(host, view);
    for key in ["telegram-text:11", "telegram-text:12", "telegram-media:11"] {
        assert!(rt.find(key).is_some());
    }
    let target = point(&rt, "telegram-media:12");
    click(&mut rt, target, PointerButton::Secondary);
    assert_eq!(
        rt.state
            .widget_fixture_state::<Telegram>(ID)
            .model
            .borrow()
            .menu_for
            .as_deref(),
        Some("12")
    );
}

#[test]
fn offline_topics_distinguish_empty_error_and_pagination() {
    let mut host = fixture(true, false);
    topics(&mut host);
    let mut rt = runtime(host, view);
    rt.update(|host, _| {
        let mut m = host.widget_fixture_state::<Telegram>(ID).model.borrow_mut();
        m.topics.clear();
        m.topics_error = Some("Fixture: unavailable".into());
    });
    advance(&mut rt);
    assert!(rt.find("telegram-topics-retry").is_some());
    assert!(rt.find("telegram-topics-empty").is_none());
    rt.update(|host, _| {
        host.widget_fixture_state::<Telegram>(ID)
            .model
            .borrow_mut()
            .topics_error = None;
    });
    advance(&mut rt);
    assert!(rt.find("telegram-topics-empty").is_some());
    rt.update(|host, _| {
        topics(host);
        host.widget_fixture_state::<Telegram>(ID)
            .model
            .borrow_mut()
            .next_cursor = Some(json!({"topicId":77}));
    });
    advance(&mut rt);
    assert!(rt.find("telegram-topics-more").is_some());
    assert!(rt.find("telegram-topic-search").is_some());
}

#[test]
#[ignore = "optional GPU snapshot of synthetic data; set UNIDTK_FIXTURE_PNG_DIR to a scratch directory"]
fn capture_synthetic_widget() {
    let dir = std::path::PathBuf::from(
        std::env::var_os("UNIDTK_FIXTURE_PNG_DIR").expect("scratch directory required"),
    );
    std::fs::create_dir_all(&dir).unwrap();
    // Rune's own GPU capture (--snap), not the live Win32 inspector door used by udtk shot.
    // The scripted context click is dispatched by Rune, never by Windows.
    let menu_script = dir.join("telegram-fixture-menu-input.json");
    let script = json!([{"t":0.08,"type":"secondary-click","key":"telegram-message:1"}]);
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&menu_script)
        .unwrap();
    serde_json::to_writer(&mut file, &script).unwrap();
    drop(file);
    for (name, state, draw) in [
        ("01-loading", 0, view as fn(&Host, &mut Cx<Host>) -> El),
        ("02-opening", 1, opening),
        ("03-thread", 1, view),
        ("04-topics", 2, view),
        ("05-error", 3, view),
        ("06-context-menu", 4, view),
    ] {
        let file = dir.join(format!("telegram-fixture-{name}.png"));
        let tree = file.with_extension("json");
        assert!(
            !file.exists() && !tree.exists(),
            "use an empty scratch directory"
        );
        let init = move || {
            let mut host = fixture(state == 0, state != 2);
            if state == 2 {
                topics(&mut host);
            }
            if state == 3 {
                host.widget_fixture_state::<Telegram>(ID)
                    .model
                    .borrow_mut()
                    .error = Some("Не удалось загрузить сообщения".into());
            }
            host
        };
        let mut args = vec![
            "--snap".to_string(),
            file.to_string_lossy().into_owned(),
            "--at".into(),
            "0.3".into(),
            "--crop".into(),
            "telegram-panel-root".into(),
            "--scale".into(),
            "1.25".into(),
        ];
        if state == 4 {
            args.extend([
                "--script".into(),
                menu_script.to_string_lossy().into_owned(),
                "--tree".into(),
                tree.to_string_lossy().into_owned(),
            ]);
        }
        rune::ensure_el_hooks();
        let spec = AppSpec::new(
            "UniDTK Telegram synthetic fixture",
            CANVAS,
            || fixture(false, true),
            draw,
        );
        App::new(spec).init(init).args(args).try_run().unwrap();
        let png = std::fs::read(file).unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n") && png.len() >= 24);
        assert!(
            png.len() <= 8 * 1024 * 1024,
            "keep captures within the native inspector's ordinary bound"
        );
        if state == 4 {
            let tree: Value = serde_json::from_slice(&std::fs::read(tree).unwrap()).unwrap();
            assert!(tree["elements"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["key"] == "telegram-message-menu"));
        }
    }
}

#[test]
fn many_folder_tabs_stay_on_one_scrollable_row_without_overlapping_chats() {
    let mut host = fixture(false, true);
    {
        let tg = host.widget_fixture_state::<Telegram>(ID);
        let folders: Vec<Value> = (1..=16)
            .map(|i| json!({ "id": i, "title": format!("Папка {i}"), "unread": i % 3 }))
            .collect();
        tg.model.borrow_mut().take_folders(&json!({
            "folders": folders,
            "mainChatListPosition": 0
        }));
    }
    let rt = runtime(host, view);
    let tabs = rect(&rt, "telegram-folder-tabs");
    let chats = rect(&rt, "telegram-chat-scroll");
    assert!(
        tabs[3] <= 38.0,
        "folder strip must stay a single scrollable row, got height {}",
        tabs[3]
    );
    assert!(
        chats[1] >= tabs[1] + tabs[3] - 0.5,
        "folder tabs ({tabs:?}) must never overlap chat list ({chats:?})"
    );
}

#[test]
fn a_folder_tab_feeds_its_own_drawn_rect_to_the_chat_list_morph() {
    let mut host = fixture(false, true);
    {
        let tg = host.widget_fixture_state::<Telegram>(ID);
        tg.model.borrow_mut().take_folders(&json!({
            "folders": [
                { "id": 1, "title": "Работа", "unread": 2 },
                { "id": 2, "title": "Новости", "unread": 0 }
            ],
            "mainChatListPosition": 0
        }));
    }
    host.widget_fixture_live_motion(1.0);
    let mut rt = runtime(host, view);
    rt.poll = Some(Host::widget_fixture_poll);
    let panel = rect(&rt, "telegram-panel-root");
    let list = rect(&rt, "telegram-chat-scroll");
    let tabs = [
        ("telegram-tab:all", model::ChatListTab::All),
        ("telegram-tab:folder:1", model::ChatListTab::Folder(1)),
        ("telegram-tab:archive", model::ChatListTab::Archive),
    ];
    for (tab_key, _) in tabs {
        let drawn = rect(&rt, tab_key);
        assert!(
            drawn[1] + drawn[3] <= list[1] + 0.5,
            "{tab_key} must sit above the chat list ({drawn:?} vs {list:?})"
        );
        let local = Placement { x: drawn[0] - panel[0], y: drawn[1] - panel[1], w: drawn[2], h: drawn[3] };
        // Every tab records the rectangle it was actually drawn at, and that exact rect — not
        // a patch projected onto the list's top edge — is what the click hands to the unfold.
        let tracked = rt
            .state
            .widget_fixture_state::<Telegram>(ID)
            .menu_anchor
            .local_rect(tab_key)
            .unwrap_or_else(|| panic!("{tab_key} never recorded its drawn rect"));
        assert!(
            (tracked.x - local.x).abs() <= 1.0
                && (tracked.y - local.y).abs() <= 1.0
                && (tracked.w - local.w).abs() <= 1.0
                && (tracked.h - local.h).abs() <= 1.0,
            "{tab_key} tracked {tracked:?} but drew {local:?}"
        );
    }
    // Clicking a tab unfolds the list from the pill's own rect over the previous tab's list;
    // the pane never resizes under the morph.
    let folder_tab = point(&rt, "telegram-tab:folder:1");
    rt.pointer_move(folder_tab.0, folder_tab.1);
    rt.button_down(folder_tab.0, folder_tab.1, PointerButton::Primary);
    rt.button_up(folder_tab.0, folder_tab.1, PointerButton::Primary);
    let mut clip = None;
    for _ in 0..5 {
        rt.frame(1.0 / 60.0);
        if let Some(presented) = rt.presented("telegram-chat-list-clip") {
            clip = Some(presented.0);
            break;
        }
    }
    let clip = clip.expect("the list unfold runs after the press");
    let pill = rect(&rt, "telegram-tab:folder:1");
    assert!(
        clip[1] >= list[1] - 0.5 && clip[1] <= list[1] + 1.0,
        "mid-flight the window anchors cleanly on the list's top edge: {clip:?} vs {list:?}"
    );
    assert!(
        clip[0] <= pill[0] + pill[2] && clip[0] + clip[2] >= pill[0],
        "and aligns horizontally with the clicked folder tab pill: {clip:?} vs {pill:?}"
    );
    assert!(
        clip[2] < list[2] - 8.0 || clip[3] < list[3] - 8.0,
        "mid-flight the window has not yet covered the full list: {clip:?} vs {list:?}"
    );
    assert!(
        rt.presented("prev-telegram-chat-scroll").is_some(),
        "the previous tab's list stays drawn underneath the clip"
    );
    assert_eq!(
        rt.state.widget_fixture_state::<Telegram>(ID).model.borrow().active_tab,
        model::ChatListTab::Folder(1)
    );
    assert_same_rect(list, rect(&rt, "telegram-chat-scroll"));
    // Settled: the underlay is dropped and the live list keeps its exact viewport.
    std::thread::sleep(std::time::Duration::from_millis(700));
    advance(&mut rt);
    assert!(
        rt.presented("prev-telegram-chat-scroll").is_none(),
        "the underlay is dropped once the morph settles"
    );
    assert_same_rect(list, rect(&rt, "telegram-chat-scroll"));
}

#[test]
fn chat_avatars_follow_the_theme_icon_mode() {
    // `folderIcons: "mono"` (Nothing Classic) washes avatars toward the theme ink; Sea Glass
    // keeps them in colour. Both come from the theme, never from a constant in the widget.
    let classic = fixture(false, true);
    assert!(classic.theme().folder_icons_mono, "Nothing Classic renders monochrome avatars");
    let rt = runtime(classic, view);
    assert_eq!(rect(&rt, "tg-header-av-slot")[2], 32.0);
    let sea_glass = fixture(false, false);
    assert!(!sea_glass.theme().folder_icons_mono, "Sea Glass keeps full-colour avatars");
    let rt = runtime(sea_glass, view);
    assert_eq!(rect(&rt, "tg-header-av-slot")[2], 32.0);
    // The dock strip snaps its avatar to whole points, so a resizing card reuses one decode.
    // It draws only while the card is still folded (`Widget::content`), hence the opening view.
    let dock = runtime(fixture(false, false), opening);
    let strip = rect(&dock, "telegram-strip:101");
    assert_eq!(strip[2], strip[2].round(), "the dock avatar must be a whole number of points");
}

#[test]
fn the_composer_plus_and_send_marks_are_centred_in_their_boxes() {
    let rt = runtime(fixture(false, true), view);
    let line = rect(&rt, "telegram-composer-row");
    let field = rect(&rt, "telegram-composer-box");
    let attach = rect(&rt, "telegram-attach-btn");
    let send = rect(&rt, "telegram-send-btn");
    for (name, part) in [("attach", attach), ("field", field), ("send", send)] {
        assert!(within(line, part), "{name} {part:?} must stay inside the row {line:?}");
    }
    // Both round buttons sit on the field's last line, as Telegram draws them.
    assert!((attach[1] + attach[3] - (field[1] + field[3])).abs() <= 1.0, "{attach:?} vs {field:?}");
    assert!((send[1] + send[3] - (field[1] + field[3])).abs() <= 1.0, "{send:?} vs {field:?}");
    // A vector mark is centred by construction; a font glyph would not be.
    for (mark, button) in [("telegram-attach-glyph", attach), ("telegram-send-glyph", send)] {
        let glyph = rect(&rt, mark);
        let (gx, gy) = (glyph[0] + glyph[2] / 2.0, glyph[1] + glyph[3] / 2.0);
        let (bx, by) = (button[0] + button[2] / 2.0, button[1] + button[3] / 2.0);
        assert!((gx - bx).abs() <= 0.6 && (gy - by).abs() <= 0.6, "{mark} {glyph:?} is off centre in {button:?}");
    }
    assert!(field[2] > 200.0, "the field keeps the remaining width: {field:?}");
    assert!((field[3] - 34.0).abs() <= 2.0, "one line keeps the 34 pt field: {field:?}");
    // On a single line, the centres of `+`, the input box and the send button share one horizontal axis.
    let field_cy = field[1] + field[3] / 2.0;
    let attach_cy = attach[1] + attach[3] / 2.0;
    let send_cy = send[1] + send[3] / 2.0;
    assert!((attach_cy - field_cy).abs() <= 0.6, "attach centre {attach_cy} != field centre {field_cy}");
    assert!((send_cy - field_cy).abs() <= 0.6, "send centre {send_cy} != field centre {field_cy}");
}

#[test]
fn composer_caps_height_and_wraps_long_unbroken_text_inside_its_box() {
    let mut rt = runtime(fixture(false, true), view);
    let initial_row = rect(&rt, "telegram-composer-row");
    let initial_field = rect(&rt, "telegram-composer-box");
    rt.update(|host, _| {
        let tg = host.widget_fixture_state::<Telegram>(ID);
        let long = format!("{}\n{}", "w".repeat(180), (0..12).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n"));
        tg.draft.replace_text(&long);
    });
    advance(&mut rt);
    let grown_row = rect(&rt, "telegram-composer-row");
    let grown_field = rect(&rt, "telegram-composer-box");
    let send = rect(&rt, "telegram-send-btn");
    assert!(
        (grown_field[2] - initial_field[2]).abs() <= 2.0,
        "long unbroken text must wrap inside the composer width: before={initial_field:?} after={grown_field:?}"
    );
    assert!(
        grown_field[3] > initial_field[3] + 20.0 && grown_field[3] <= 125.0,
        "composer must grow up to 5 lines and cap height with internal scroll: {grown_field:?}"
    );
    assert!(
        within(grown_row, send) && within(initial_row, [send[0], initial_row[1], send[2], initial_row[3]]),
        "send button must stay inside the composer row: send={send:?} row={grown_row:?}"
    );
}

#[test]
fn a_video_message_reserves_its_media_box_before_the_poster_arrives() {
    let mut rt = runtime(fixture(false, true), view);
    let thread = rect(&rt, "telegram-thread-scroll");
    rt.update(|host, _| {
        host.widget_fixture_state::<Telegram>(ID).model.borrow_mut().take_messages(&json!([
            {
                "id": "1", "from": "fixture-bot", "canBeSaved": true, "text": "Клип", "time": "1767438000",
                "attachmentKind": "video", "attachmentWidth": 1280, "attachmentHeight": 720,
                "attachmentDuration": 42
            }
        ]));
    });
    advance(&mut rt);
    let media = rect(&rt, "telegram-media:1");
    assert!(
        (media[2] - 320.0).abs() <= 1.0 && (media[3] - 180.0).abs() <= 1.0,
        "the video keeps its panel-sized box: {media:?}"
    );
    // Nothing decoded yet, so the poster and its play badge are absent but the box is reserved.
    assert!(rt.find("telegram-play-badge:1").is_none());
    assert_same_rect(thread, rect(&rt, "telegram-thread-scroll"));
}

#[test]
fn the_pin_bar_pages_through_several_pins_and_unpins_in_place() {
    let mut host = fixture(false, true);
    {
        let tg = host.widget_fixture_state::<Telegram>(ID);
        let mut m = tg.model.borrow_mut();
        let pins: Vec<Value> = ["1", "2", "3"]
            .iter()
            .map(|id| json!({ "id": id, "from": "fixture-bot", "text": format!("Закреп {id}"), "time": "1767438000" }))
            .collect();
        m.take_pins(&json!(pins));
    }
    let mut rt = runtime(host, view);
    let thread = rect(&rt, "telegram-thread-scroll");
    let header = rect(&rt, "telegram-header");
    let bar = rect(&rt, "telegram-pin-bar");
    assert!(bar[1] >= header[1] + header[3], "floating pin strip must sit below the header: bar={bar:?} header={header:?}");
    assert!(rt.find("telegram-pin-prev").is_some());
    assert!(rt.find("telegram-pin-next").is_some());
    // Writable chats show unpin immediately on the floating strip without requiring a prior RMB menu.
    assert!(rt.find("telegram-pin-unpin").is_some());
    assert_same_rect(thread, rect(&rt, "telegram-thread-scroll"));

    let next = point(&rt, "telegram-pin-next");
    click(&mut rt, next, PointerButton::Primary);
    {
        let tg = rt.state.widget_fixture_state::<Telegram>(ID);
        let m = tg.model.borrow();
        assert_eq!(m.pin_index, 1, "the next-pin control pages the bar");
        assert_eq!(m.pinned.as_ref().map(|pin| pin.id.as_str()), Some("2"));
    }
    let prev = point(&rt, "telegram-pin-prev");
    click(&mut rt, prev, PointerButton::Primary);
    {
        let tg = rt.state.widget_fixture_state::<Telegram>(ID);
        let m = tg.model.borrow();
        assert_eq!(m.pin_index, 0, "the prev-pin control steps back");
        assert_eq!(m.pinned.as_ref().map(|pin| pin.id.as_str()), Some("1"));
    }
    assert_same_rect(thread, rect(&rt, "telegram-thread-scroll"));

    // Read-only channels hide the unpin control while keeping navigation.
    rt.update(|host, _| {
        host.widget_fixture_state::<Telegram>(ID).model.borrow_mut().can_post = Some(false);
    });
    advance(&mut rt);
    assert!(rt.find("telegram-pin-unpin").is_none(), "read-only chats hide the unpin control");
    assert!(rt.find("telegram-pin-next").is_some());
}

/// The live Windows bug: TDLib references the original source of media the user
/// sent from this PC in place (outgoing `inputFileLocal` files are never copied
/// into `files_directory`), so the attachment path lies outside the cache root.
/// An outgoing message attests that source and the player must open; the same
/// path on an incoming message stays rejected.
#[cfg(windows)]
#[test]
fn an_outgoing_video_source_outside_the_cache_opens_the_player() {
    struct TempVideo {
        dir: std::path::PathBuf,
        path: std::path::PathBuf,
    }
    impl Drop for TempVideo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    let dir = std::env::temp_dir().join(format!(
        "unidtk-telegram-visual-video-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("sent.mp4");
    std::fs::write(&path, b"fake user-sent video").unwrap();
    let tmp = TempVideo { dir, path };
    let source = tmp.path.to_string_lossy().into_owned();
    let history = |from: &str| {
        json!([{
            "id": "1", "from": from, "canBeSaved": true, "text": "Клип", "time": "1767438000",
            "attachmentKind": "video", "attachmentWidth": 1280, "attachmentHeight": 720,
            "attachmentDuration": 42, "attachmentLocalPath": source
        }])
    };

    let mut rt = runtime(fixture(false, true), view);
    rt.update(|host, _| {
        host.widget_fixture_state::<Telegram>(ID)
            .model
            .borrow_mut()
            .take_messages(&history("me"));
    });
    advance(&mut rt);
    let media = point(&rt, "telegram-media:1");
    click(&mut rt, media, PointerButton::Primary);
    {
        let tg = rt.state.widget_fixture_state::<Telegram>(ID);
        assert!(
            tg.player.is_some(),
            "an attested outgoing source outside the cache must open the player"
        );
    }
    assert!(
        rt.find("telegram-player").is_some(),
        "the player card must be presented after the click"
    );

    // Negative control: the same out-of-cache path on an incoming message is
    // not attested and must stay rejected.
    rt.update(|host, _| {
        let tg = host.widget_fixture_state::<Telegram>(ID);
        tg.player = None;
        tg.model.borrow_mut().take_messages(&history("fixture-bot"));
    });
    advance(&mut rt);
    let media = point(&rt, "telegram-media:1");
    click(&mut rt, media, PointerButton::Primary);
    {
        let tg = rt.state.widget_fixture_state::<Telegram>(ID);
        assert!(
            tg.player.is_none(),
            "an unattested out-of-cache path must stay rejected"
        );
    }
}

/// Presses a key and runs frames until its morph clip is presented, so the assertions below
/// sample the unfold while it runs no matter how many frames the press handler needs.
fn press_and_running_clip(rt: &mut Runtime<Host>, key: &str, clip_key: &str) -> [f32; 4] {
    let p = point(rt, key);
    rt.pointer_move(p.0, p.1);
    rt.button_down(p.0, p.1, PointerButton::Primary);
    rt.button_up(p.0, p.1, PointerButton::Primary);
    for _ in 0..5 {
        rt.frame(1.0 / 60.0);
        if let Some(presented) = rt.presented(clip_key) {
            return presented.0;
        }
    }
    panic!("the {clip_key} unfold never ran after pressing {key}");
}

#[test]
fn a_chat_row_unfolds_the_main_pane_from_its_exact_rect_over_the_previous_pane() {
    let mut host = fixture(false, true);
    host.widget_fixture_live_motion(1.0);
    let mut rt = runtime(host, view);
    rt.poll = Some(Host::widget_fixture_poll);
    let row = rect(&rt, "telegram-chat:102");
    let main = rect(&rt, "telegram-main-pane");
    let list_before = rect(&rt, "telegram-chat-scroll");
    assert!(
        row[0] + row[2] <= main[0] + 0.5,
        "the chat row sits in the sidebar, left of the main pane: {row:?} vs {main:?}"
    );
    let clip = press_and_running_clip(&mut rt, "telegram-chat:102", "telegram-main-clip");
    // (a) The window projects cleanly onto the main pane's left divider right beside the clicked
    // row (zero dead frames over the sidebar, zero sidebar clipping) and expands from that band.
    assert!(
        clip[0] >= main[0] - 0.5 && clip[0] <= main[0] + 1.0,
        "mid-flight the window stays anchored on the main pane left edge: {clip:?} vs {main:?}"
    );
    assert!(
        clip[2] < main[2] - 8.0 || clip[3] < main[3] - 8.0,
        "mid-flight the window has not yet covered the full pane: {clip:?} vs {main:?}"
    );
    assert!(
        clip[1] <= row[1] + row[3] && clip[1] + clip[3] >= row[1],
        "the unfolding window stays aligned with the clicked sidebar row band: {clip:?} vs {row:?}"
    );
    // (b) The previous pane — chat 101's thread — stays drawn underneath the clip under `prev-`.
    assert!(
        rt.presented("prev-telegram-message:1").is_some(),
        "the previous thread stays present underneath during the transition"
    );
    {
        let tg = rt.state.widget_fixture_state::<Telegram>(ID);
        assert_eq!(tg.model.borrow().open_chat.as_deref(), Some("102"));
        assert!(tg.prev_main.borrow().is_some(), "the previous pane is snapshotted");
    }
    // (c) The sidebar viewport keeps its geometry through the transition.
    assert_same_rect(list_before, rect(&rt, "telegram-chat-scroll"));
    // Settled: the underlay and its snapshot are dropped, the clip covers the whole pane.
    std::thread::sleep(std::time::Duration::from_millis(700));
    advance(&mut rt);
    assert!(
        rt.presented("prev-telegram-message:1").is_none(),
        "the underlay is dropped once the morph settles"
    );
    {
        let tg = rt.state.widget_fixture_state::<Telegram>(ID);
        assert!(tg.prev_main.borrow().is_none(), "the snapshot is released once settled");
    }
    assert_same_rect(list_before, rect(&rt, "telegram-chat-scroll"));
    assert_same_rect(main, rect(&rt, "telegram-main-clip"));
}

#[test]
fn a_forum_topic_row_unfolds_the_thread_from_its_exact_rect_over_the_topic_list() {
    let mut host = fixture(false, false);
    host.widget_fixture_live_motion(1.0);
    let mut rt = runtime(host, view);
    rt.poll = Some(Host::widget_fixture_poll);
    rt.update(|host, _| topics(host));
    advance(&mut rt);
    let topic = rect(&rt, "telegram-topic:77");
    let main = rect(&rt, "telegram-main-pane");
    assert!(within(main, topic), "the topic row sits inside the main pane: {topic:?} vs {main:?}");
    let clip = press_and_running_clip(&mut rt, "telegram-topic:77", "telegram-main-clip");
    // (a) The window starts at the pressed row's own rect and has not yet covered the pane.
    assert!(
        clip[2] < main[2] - 8.0 || clip[3] < main[3] - 8.0,
        "mid-flight the window has not yet covered the pane: {clip:?} vs {main:?}"
    );
    assert!(
        clip[0] < topic[0] + topic[2]
            && clip[0] + clip[2] > topic[0]
            && clip[1] < topic[1] + topic[3]
            && clip[1] + clip[3] > topic[1],
        "the window still overlaps the pressed row: {clip:?} vs {topic:?}"
    );
    // (b) The topic list stays drawn underneath the unfolding thread under `prev-`.
    assert!(
        rt.presented("prev-telegram-topics-scroll").is_some(),
        "the topic list stays present underneath during the transition"
    );
    // Settled: the underlay is dropped.
    std::thread::sleep(std::time::Duration::from_millis(700));
    advance(&mut rt);
    assert!(
        rt.presented("prev-telegram-topics-scroll").is_none(),
        "the underlay is dropped once the morph settles"
    );
}

#[test]
fn repeated_chat_switches_unfold_every_time_with_namespaced_underlay() {
    let mut host = fixture(false, true);
    host.widget_fixture_live_motion(1.0);
    let mut rt = runtime(host, view);
    rt.poll = Some(Host::widget_fixture_poll);
    let main = rect(&rt, "telegram-main-pane");

    // Switch #1: 101 -> 102
    let clip1 = press_and_running_clip(&mut rt, "telegram-chat:102", "telegram-main-clip");
    assert!(
        clip1[0] >= main[0] - 0.5 && (clip1[2] < main[2] - 8.0 || clip1[3] < main[3] - 8.0),
        "switch #1 must unfold inside main pane from row 102 edge: {clip1:?} vs {main:?}"
    );
    assert!(
        rt.presented("prev-telegram-main-pane").is_some(),
        "underlay main pane must be namespaced under prev- so it never collides with live keys"
    );
    assert!(
        rt.presented("prev-telegram-message:1").is_some(),
        "underlay messages must be namespaced under prev-"
    );
    std::thread::sleep(std::time::Duration::from_millis(700));
    advance(&mut rt);
    assert!(rt.presented("prev-telegram-main-pane").is_none(), "underlay drops after switch #1 settles");

    // Switch #2: 102 -> 101 (must animate cleanly a second time!)
    let clip2 = press_and_running_clip(&mut rt, "telegram-chat:101", "telegram-main-clip");
    assert!(
        clip2[0] >= main[0] - 0.5 && (clip2[2] < main[2] - 8.0 || clip2[3] < main[3] - 8.0),
        "switch #2 must unfold inside main pane from row 101 edge: {clip2:?} vs {main:?}"
    );
    assert!(rt.presented("prev-telegram-main-pane").is_some(), "switch #2 underlay is namespaced");
    std::thread::sleep(std::time::Duration::from_millis(700));
    advance(&mut rt);
    assert!(rt.presented("prev-telegram-main-pane").is_none(), "underlay drops after switch #2 settles");

    // Switch #3: 101 -> 102 again (same target & origin geometry as switch #1!)
    let clip3 = press_and_running_clip(&mut rt, "telegram-chat:102", "telegram-main-clip");
    assert!(
        clip3[0] >= main[0] - 0.5 && (clip3[2] < main[2] - 8.0 || clip3[3] < main[3] - 8.0),
        "switch #3 must unfold cleanly inside main pane from row 102 again: {clip3:?} vs {main:?}"
    );
    std::thread::sleep(std::time::Duration::from_millis(700));
    advance(&mut rt);
    assert!(rt.presented("prev-telegram-main-pane").is_none(), "underlay drops after switch #3 settles");
}

#[test]
fn folder_tab_unfold_namespaces_virtual_chat_row_keys_with_zero_duplicates() {
    let mut host = fixture(false, true);
    host.widget_fixture_live_motion(1.0);
    let mut rt = runtime(host, view);
    rt.poll = Some(Host::widget_fixture_poll);
    rt.update(|host, _| {
        let tg = host.widget_fixture_state::<Telegram>(ID);
        let mut m = tg.model.borrow_mut();
        let chats = m.chats.clone();
        m.folders = vec![model::ChatFolder { id: 2, title: "Личные".into(), icon: None, unread: 0 }];
        m.folder_chats.insert(2, chats);
        m.active_tab = model::ChatListTab::Folder(2);
    });
    advance(&mut rt);

    let list = rect(&rt, "telegram-chat-scroll");
    let clip = press_and_running_clip(&mut rt, "telegram-tab:all", "telegram-chat-list-clip");
    assert!(clip[2] < list[2] - 8.0 || clip[3] < list[3] - 8.0, "folder tab must unfold chat list: {clip:?} vs {list:?}");
    // Advance mid-flight (~60ms) so the clip opens past row 0 and both live & underlay
    // virtual_rows materialize their rows simultaneously.
    std::thread::sleep(std::time::Duration::from_millis(60));
    rt.frame(1.0 / 60.0);
    rt.frame(1.0 / 60.0);
    let p_scroll = rt.presented("prev-telegram-chat-scroll");
    let l_scroll = rt.presented("telegram-chat-scroll");
    let l_rows = rt.presented("telegram-chat-rows");
    let l_clip = rt.presented("telegram-chat-list-clip");
    let p_row = rt.presented("prev-telegram-chat:101").is_some();
    let p_vrow = rt.presented("prev-101").is_some();
    let l_row = rt.presented("telegram-chat:101").is_some();
    let l_vrow = rt.presented("101").is_some();
    assert!(
        p_scroll.is_some() && p_row && p_vrow && l_row && l_vrow,
        "p_scroll={p_scroll:?} l_scroll={l_scroll:?} l_rows={l_rows:?} l_clip={l_clip:?} p_row={p_row} p_vrow={p_vrow} l_row={l_row} l_vrow={l_vrow}"
    );
}

#[test]
fn inline_voice_and_circular_video_note_render_in_bubble_without_modal_player() {
    let host = fixture(false, true);
    let mut rt = runtime(host, view);
    rt.update(|host, _| {
        let tg = host.widget_fixture_state::<Telegram>(ID);
        let mut m = tg.model.borrow_mut();
        m.take_messages(&json!([
            {
                "id": "501",
                "from": "peer",
                "text": "",
                "attachmentKind": "voice",
                "attachmentDuration": 23,
                "attachmentWaveform": "//////8=",
                "attachmentFileId": 77
            },
            {
                "id": "502",
                "from": "peer",
                "text": "",
                "attachmentKind": "videoNote",
                "attachmentDuration": 14,
                "attachmentFileId": 78
            }
        ]));
    });
    advance(&mut rt);

    assert!(rt.presented("telegram-voice:501").is_some(), "voice bubble must render inline");
    assert!(rt.presented("telegram-voice-play:501").is_some(), "voice play button must exist");
    assert!(rt.presented("telegram-voice-wave:501").is_some(), "voice waveform row must exist");
    let circle = rect(&rt, "telegram-media:502");
    assert!(
        (circle[2] - 188.0).abs() < 1.0 && (circle[3] - 188.0).abs() < 1.0,
        "videoNote must render as a 188x188 inline circle, got {circle:?}"
    );
    assert!(rt.presented("tg-player").is_none(), "inline media must not open modal player popup");
}

#[test]
fn chat_header_displays_group_member_and_online_counts_and_many_pins_page_cleanly() {
    let host = fixture(false, true);
    let mut rt = runtime(host, view);
    rt.update(|host, _| {
        let tg = host.widget_fixture_state::<Telegram>(ID);
        let mut m = tg.model.borrow_mut();
        m.take_chats(&json!([
            {
                "id": "-10042",
                "title": "Design Team",
                "kind": "supergroup",
                "memberCount": 1250,
                "onlineMemberCount": 42
            }
        ]));
        m.open_chat = Some("-10042".into());
        let pins: Vec<serde_json::Value> = (1..=25)
            .rev()
            .map(|i| json!({ "id": i.to_string(), "from": "peer", "text": format!("Pinned #{i}") }))
            .collect();
        m.take_pins(&serde_json::Value::Array(pins));
    });
    advance(&mut rt);

    {
        let tg = rt.state.widget_fixture_state::<Telegram>(ID);
        let m = tg.model.borrow();
        let (subtitle, _) = crate::view::thread_subtitle_for_test(&m, "-10042");
        assert_eq!(subtitle, "1 250 участн., 42 в сети");
        assert_eq!(m.pins.len(), 25, "all 25 pins must be retained without an 8-pin cap");
    }
    let pin_bar = rect(&rt, "telegram-pin-bar");
    assert!(pin_bar[3] > 28.0 && pin_bar[3] < 60.0, "25-pin bar must stay compact: {pin_bar:?}");
    let next = point(&rt, "telegram-pin-next");
    click(&mut rt, next, PointerButton::Primary);
    {
        let tg = rt.state.widget_fixture_state::<Telegram>(ID);
        let m = tg.model.borrow();
        assert_eq!(m.pin_index, 1, "stepping through 25 pins advances to pin 2");
        assert_eq!(m.pinned.as_ref().map(|p| p.id.as_str()), Some("24"));
    }
}
