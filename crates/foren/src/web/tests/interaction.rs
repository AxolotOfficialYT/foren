use super::*;

// Exercise the real egui view, layout, worker and page channel with an
// in-memory document. This needs neither a display nor a local HTTP server.
struct TestPage {
    ctx: egui::Context,
    actions: Vec<crate::app::Action>,
    session: WebSession,
    copies: Vec<String>,
    find: crate::pages::web::FindState,
    painted_text: Vec<(String, egui::Rect, egui::Rect)>,
    worker: Option<thread::JoinHandle<()>>,
}

impl TestPage {
    fn open(markup: &str) -> Self {
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx);
        let mut doc = html::parse(markup);
        let scripts_pending = needs_dom_worker(&doc);
        let (tx, rx) = mpsc::channel();
        let (ui_tx, ui_rx) = mpsc::channel();
        let mut session = test_session(rx);
        session.event_tx = Some(ui_tx);
        session.alive.store(true, Ordering::Relaxed);
        let page = LoadedPage {
            final_url: session.url.clone(),
            base_url: document_base_url(&doc, &session.url),
            html: serialize_page(&mut doc, scripts_pending),
            scripts_pending,
            styles: css::DocumentStyles::default(),
            title: None,
            fonts: Vec::new(),
            favicon_url: None,
            needs_js: false,
        };
        let alive = session.alive.clone();
        let repaint = ctx.clone();
        let worker = thread::Builder::new()
            .stack_size(32 * 1024 * 1024)
            .spawn(move || {
                run_loaded_page(page, tx, alive, repaint, Some(ui_rx));
            })
            .unwrap();
        let mut test = Self {
            ctx,
            actions: Vec::new(),
            session,
            copies: Vec::new(),
            find: Default::default(),
            painted_text: Vec::new(),
            worker: Some(worker),
        };
        test.wait_for(|_, s| matches!(&s.state, SessionState::Ready(p) if !p.scripts_pending));
        test.frame(Vec::new());
        test
    }

    fn wait_for(&mut self, done: impl Fn(&Poll, &WebSession) -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let poll = self.session.poll();
            if done(&poll, &self.session) {
                break;
            }
            assert!(!matches!(poll, Poll::Failed), "worker stopped");
            if std::time::Instant::now() >= deadline {
                let html = match &self.session.state {
                    SessionState::Ready(p) => &p.html[..],
                    _ => "no page",
                };
                panic!("page did not reach expected state: {html}");
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn frame(&mut self, events: Vec<egui::Event>) {
        self.zoomed_frame(events, 1.0);
    }

    fn zoomed_frame(&mut self, events: Vec<egui::Event>, zoom: f32) {
        self.render(events, zoom, false);
    }

    fn render(&mut self, events: Vec<egui::Event>, zoom: f32, browser_keyboard: bool) {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 500.0),
            )),
            events,
            ..Default::default()
        };
        let output = self.ctx.run_ui(raw, |ui| {
            crate::pages::web::show(
                ui,
                1,
                &mut self.session,
                zoom,
                &crate::theme::THEMES[0].palette,
                &mut crate::images::ImageCache::default(),
                &mut None,
                &mut self.actions,
                &mut self.find,
                browser_keyboard,
            );
        });
        self.painted_text.clear();
        for part in &output.shapes {
            if let egui::Shape::Text(text) = &part.shape {
                self.painted_text.push((
                    text.galley.text().to_owned(),
                    text.galley.rect.translate(text.pos.to_vec2()),
                    part.clip_rect,
                ));
            }
        }
        for command in &output.platform_output.commands {
            if let egui::OutputCommand::CopyText(text) = command {
                self.copies.push(text.clone());
            }
        }
        output.drop_without_applying_deltas();
    }

    fn wait_title(&mut self, title: &str) {
        self.wait_for(|_, s| {
            matches!(&s.state, SessionState::Ready(p)
            if p.title.as_deref() == Some(title))
        });
    }

    fn click(&mut self, pos: egui::Pos2) {
        for pressed in [true, false] {
            self.frame(vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ]);
        }
        self.frame(Vec::new());
    }

    fn click_text(&mut self, word: &str) {
        self.frame(Vec::new());
        let layout = &self.session.layout_cache.as_ref().unwrap().layout;
        let (x, y, w, h) = layout
            .items
            .iter()
            .find(|it| matches!(it, foren_core::layout::Item::Text { text, .. } if text == word))
            .expect("visible text")
            .bounds();
        self.click(egui::pos2(
            x + w * 0.5,
            y + h * 0.5 - self.session.scroll_offset,
        ));
    }

    fn key(&mut self, key: egui::Key, text: Option<&str>) {
        self.key_with_modifiers(key, text, egui::Modifiers::NONE);
    }

    fn key_with_modifiers(
        &mut self,
        key: egui::Key,
        text: Option<&str>,
        modifiers: egui::Modifiers,
    ) {
        let event = |pressed| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers,
        };
        let mut events = vec![event(true)];
        if let Some(text) = text {
            events.push(egui::Event::Text(text.into()));
        }
        events.push(event(false));
        self.frame(events);
    }
}

impl Drop for TestPage {
    fn drop(&mut self) {
        self.session.alive.store(false, Ordering::Relaxed);
        self.session.event_tx = None;
        self.worker.take().unwrap().join().unwrap();
    }
}

#[test]
fn rendered_form_accepts_text_and_submits_once_without_a_script_tag() {
    let mut page = TestPage::open(
        r#"<form action="/search">
        <input id="q" name="q" placeholder="Search">
        <button type="submit">Search</button>
    </form>"#,
    );
    let control = &page
        .session
        .layout_cache
        .as_ref()
        .unwrap()
        .layout
        .form_controls[0];
    let id = control.node_id;
    page.click(egui::pos2(control.x + 5.0, control.y + control.h / 2.0));
    assert_eq!(page.session.focused_control, Some(id));
    page.key(egui::Key::A, Some("a"));
    page.key(egui::Key::B, Some("b"));
    assert_eq!(page.session.input_buffer, Some((id, "ab".into())));
    page.wait_for(
        |_, s| matches!(&s.state, SessionState::Ready(p) if p.html.contains("value=\"ab\"")),
    );
    page.key(egui::Key::Enter, None);
    page.wait_for(|poll, _| {
        if let Poll::Navigate(nav) = poll {
            assert_eq!(nav.url, "https://example.test/search?q=ab");
            true
        } else {
            false
        }
    });
    // A later edit must come back without a second navigation in the queue.
    page.key(egui::Key::C, Some("c"));
    page.wait_for(|poll, s| {
        assert!(!matches!(poll, Poll::Navigate(_)), "duplicate form submit");
        matches!(&s.state, SessionState::Ready(p) if p.html.contains("value=\"abc\""))
    });
}

#[test]
fn rendered_editor_respects_cancelled_enter_and_commits_only_changed_text() {
    let mut page = TestPage::open(
        r#"<form action="/search">
      <input name="q" maxlength="2"><button>Go</button>
      <script>
        var log = [], block = true;
        document.addEventListener('keydown', function(e) {
          if (e.key === 'Enter' && block) {
            block = false;
            e.preventDefault();
            log.push('blocked');
            document.title = log.join('|');
          }
        });
        ['input', 'change', 'submit'].forEach(function(type) {
          document.addEventListener(type, function(e) {
            if (type === 'submit') e.preventDefault();
            log.push(type);
            document.title = log.join('|');
          });
        });
      </script></form>"#,
    );
    let control = &page
        .session
        .layout_cache
        .as_ref()
        .unwrap()
        .layout
        .form_controls[0];
    let id = control.node_id;
    page.click(egui::pos2(control.x + 5.0, control.y + control.h / 2.0));
    page.key(egui::Key::A, Some("a"));
    page.key(egui::Key::Enter, None);
    page.key(egui::Key::B, Some("b"));
    page.key(egui::Key::C, Some("c"));
    assert_eq!(page.session.input_buffer, Some((id, "ab".into())));
    page.key(egui::Key::Enter, None);
    page.key(egui::Key::Enter, None);
    page.wait_for(|poll, s| {
        assert!(!matches!(poll, Poll::Navigate(_)), "cancelled submit");
        matches!(&s.state, SessionState::Ready(p)
            if p.title.as_deref() == Some("input|blocked|input|change|submit|submit"))
    });
}

#[test]
fn rendered_scroll_into_view_waits_for_layout_and_keyboard_defaults_are_cancelable() {
    let mut page = TestPage::open(
        r#"<body style="margin:0">
      <div style="height:760px">Start</div>
      <div id="target" style="height:40px">Target</div>
      <div style="height:900px">End</div>
      <script>
        document.getElementById('target').scrollIntoView({block:'center'});
        document.addEventListener('keydown', function(e) {
          if (e.key === 'PageDown') { e.preventDefault(); document.title = 'blocked'; }
        });
        window.addEventListener('scroll', function() { document.title = 'at ' + scrollY; });
      </script></body>"#,
    );
    page.wait_for(|_, s| s.requested_scroll.is_some());
    page.frame(Vec::new());
    let y = page.session.scroll_offset;
    let (_, _, viewport) = page.session.last_scroll_sent.unwrap();
    assert!((y - (780.0 - viewport * 0.5)).abs() < 1.0, "offset {y}");
    page.wait_for(|_, s| {
        matches!(&s.state, SessionState::Ready(p)
        if p.title.as_deref() == Some(&format!("at {y}")))
    });
    page.key(egui::Key::PageDown, None);
    page.wait_for(|_, s| {
        matches!(&s.state, SessionState::Ready(p)
        if p.title.as_deref() == Some("blocked"))
    });
    assert!(page.session.requested_scroll.is_none());
    assert_eq!(page.session.scroll_offset, y);
    page.key(egui::Key::ArrowDown, None);
    page.wait_for(|_, s| s.requested_scroll.is_some());
    page.frame(Vec::new());
    assert!((page.session.scroll_offset - y - 48.0).abs() < 1.0);
}

#[test]
fn rendered_relative_scroll_coalesces_and_root_scroll_top_clamps_at_zoom() {
    let mut page = TestPage::open(
        r#"<body style="margin:0">
      <div style="height:1250px">Tall page</div>
      <script>
        document.addEventListener('keydown', function(e) {
          if (e.key === 'a') { window.scroll({top: 170}); window.scrollBy(0, -20); }
          if (e.key === 'b') document.documentElement.scrollTop = 50000;
          if (e.key === 'c') document.body.scrollBy({top: -50000});
        });
        window.onscroll = function() {
          document.title = [window.scrollY, document.body.scrollTop, pageYOffset].join('|');
        };
      </script></body>"#,
    );
    for (key, text, expected) in [
        (egui::Key::A, "a", 150.0),
        (egui::Key::B, "b", 1000.0),
        (egui::Key::C, "c", 0.0),
    ] {
        page.zoomed_frame(
            vec![
                egui::Event::Key {
                    key,
                    physical_key: Some(key),
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::Text(text.into()),
                egui::Event::Key {
                    key,
                    physical_key: Some(key),
                    pressed: false,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            2.0,
        );
        page.wait_for(|_, s| s.requested_scroll.is_some());
        page.zoomed_frame(Vec::new(), 2.0);
        let actual = page.session.scroll_offset / 2.0;
        assert!(
            (actual - expected).abs() < 1.0,
            "{key:?} had {actual} CSS px"
        );
        let title = format!("{actual}|{actual}|{actual}");
        page.wait_for(|_, s| {
            matches!(&s.state, SessionState::Ready(p)
            if p.title.as_deref() == Some(title.as_str()))
        });
    }
}

#[test]
fn rendered_form_resolves_a_relative_base_once_and_omits_a_disabled_selection() {
    let mut page = TestPage::open(
        r#"<head><base href="assets/"></head><body>
      <form action="find"><input name="q" value="fern">
        <select name="lang">
          <option disabled selected>Select a language</option>
          <option value="pl">Polish</option>
        </select>
      </form>
      <form><input name="second" value="1"></form>
      <script>document.title = [location.href, document.baseURI].join('|');</script>
    </body>"#,
    );
    let SessionState::Ready(loaded) = &page.session.state else {
        unreachable!()
    };
    assert_eq!(
        loaded.title.as_deref(),
        Some("https://example.test/|https://example.test/assets/")
    );
    for (index, expected) in [
        (0, "https://example.test/assets/find?q=fern"),
        (2, "https://example.test/?second=1"),
    ] {
        let node_id = page
            .session
            .layout_cache
            .as_ref()
            .unwrap()
            .layout
            .form_controls[index]
            .node_id;
        page.session
            .event_sender()
            .unwrap()
            .send(UiEvent::SubmitForm { node_id })
            .unwrap();
        page.wait_for(|poll, _| {
            if let Poll::Navigate(nav) = poll {
                assert_eq!(nav.url, expected);
                true
            } else {
                false
            }
        });
    }
}

#[test]
fn rendered_nested_link_dispatches_before_native_navigation() {
    let mut page = TestPage::open(
        r#"<head><base href="assets/"></head><body>
      <a href="stop" onclick="document.title = event.target.id; return false">
        <span id="blocked">Cancel</span>
      </a>
      <a href="go"><b>Continue</b></a>
    </body>"#,
    );
    page.click_text("Cancel");
    page.wait_for(|poll, s| {
        assert!(!matches!(poll, Poll::Navigate(_)), "cancelled link");
        matches!(&s.state, SessionState::Ready(p) if p.title.as_deref() == Some("blocked"))
    });
    page.click_text("Continue");
    page.wait_for(|poll, _| {
        if let Poll::Navigate(nav) = poll {
            assert_eq!(nav.url, "https://example.test/assets/go");
            true
        } else {
            false
        }
    });
    assert!(!page
        .actions
        .iter()
        .any(|a| matches!(a, crate::app::Action::Navigate(_))));
}

#[test]
fn rendered_labels_activate_the_associated_checkbox_once_and_space_keeps_its_value() {
    let mut page = TestPage::open(
        r#"<body>
      <input type="checkbox" id="a" value="stable">
      <label for="a"><span>First</span></label>
      <label><input type="checkbox" id="b" value="other">Second</label>
      <script>
        var changes = [];
        document.addEventListener('change', function(e) {
          changes.push([e.target.id, e.target.checked, e.target.value].join('-'));
          document.title = changes.join('|');
        });
      </script></body>"#,
    );
    page.click_text("First");
    page.wait_for(|_, s| {
        matches!(&s.state, SessionState::Ready(p)
        if p.title.as_deref() == Some("a-true-stable"))
    });
    page.key(egui::Key::Space, Some(" "));
    page.wait_for(|_, s| {
        matches!(&s.state, SessionState::Ready(p)
        if p.title.as_deref() == Some("a-true-stable|a-false-stable"))
    });
    page.click_text("Second");
    page.wait_for(|_, s| {
        matches!(&s.state, SessionState::Ready(p)
        if p.title.as_deref() == Some("a-true-stable|a-false-stable|b-true-other"))
    });
}

#[test]
fn rendered_static_page_supports_hover_and_percent_encoded_fragments_without_js() {
    let mut page = TestPage::open(
        r##"<head><style>
      #start { height: 48px; background: blue }
      #start:hover { background: red }
    </style></head><body style="margin:0">
      <div id="start"><a href="#caf%C3%A9">Next</a></div>
      <div style="height:752px"></div>
      <div id="café" style="height:600px">Destination</div>
    </body>"##,
    );
    assert!(page.session.event_sender().is_none());
    page.frame(vec![egui::Event::PointerMoved(egui::pos2(72.0, 25.0))]);
    page.frame(Vec::new());
    assert!(page
        .session
        .layout_cache
        .as_ref()
        .unwrap()
        .layout
        .items
        .iter()
        .any(|it| matches!(
            it, foren_core::layout::Item::Rect { color, .. } if *color == Color::rgb(255, 0, 0)
        )));
    page.click_text("Next");
    let Some(crate::app::Action::Navigate(url)) = page.actions.last() else {
        panic!("expected native navigation, got {:?}", page.actions);
    };
    assert_eq!(url, "https://example.test/#caf%C3%A9");
    assert!(page.session.jump_to_fragment(url));
    page.frame(Vec::new());
    assert!(
        (page.session.scroll_offset - 800.0).abs() < 1.0,
        "offset {}",
        page.session.scroll_offset
    );
    assert!(!page
        .session
        .jump_to_fragment("https://example.test/other#start"));
    assert!(!page
        .session
        .jump_to_fragment("https://elsewhere.test/#start"));
    assert!(page.session.jump_to_fragment("https://example.test/"));
    page.frame(Vec::new());
    assert_eq!(page.session.scroll_offset, 0.0);
}

#[test]
fn rendered_fragment_navigation_keeps_the_worker_and_edited_value() {
    let mut page = TestPage::open(
        r##"<body style="margin:0">
      <input id="entry" name="entry"><a href="#end">Jump</a>
      <div style="height:800px"></div>
      <div id="end" style="height:650px">Destination</div>
      <script>
        var changes = 0;
        window.onhashchange = function() {
          document.title = [++changes, location.hash, document.getElementById('entry').value].join('|');
        };
      </script></body>"##,
    );
    let input = &page
        .session
        .layout_cache
        .as_ref()
        .unwrap()
        .layout
        .form_controls[0];
    page.click(egui::pos2(input.x + 5.0, input.y + input.h * 0.5));
    page.key(egui::Key::F, Some("f"));
    page.click_text("Jump");
    let url = "https://example.test/#end";
    page.wait_for(|poll, _| matches!(poll, Poll::Navigate(nav) if nav.url == url));
    assert!(page.session.jump_to_fragment(url));
    page.wait_for(|_, s| {
        matches!(&s.state, SessionState::Ready(p)
        if p.title.as_deref() == Some("1|#end|f"))
    });
    page.frame(Vec::new());
    assert!(page.session.scroll_offset >= 800.0);
    assert!(page.session.jump_to_fragment("https://example.test/"));
    page.wait_for(|_, s| {
        matches!(&s.state, SessionState::Ready(p)
        if p.title.as_deref() == Some("2||f"))
    });
    page.frame(Vec::new());
    assert_eq!(page.session.scroll_offset, 0.0);
}

#[test]
fn rendered_tab_order_syncs_labels_editors_and_shift_tab() {
    let mut page = TestPage::open(
        r#"<body>
      <label for="first">Name</label>
      <input id="first" name="first" tabindex="1">
      <input disabled>
      <input type="hidden">
      <input tabindex="-1">
      <input style="display:none">
      <input id="next" name="next">
      <script>
        var log = [];
        document.addEventListener('change', function(e) {
          log.push(e.target.id + ':' + e.target.value);
          document.title = log.join('|');
        });
      </script></body>"#,
    );
    let controls = &page
        .session
        .layout_cache
        .as_ref()
        .unwrap()
        .layout
        .form_controls;
    let first = controls.first().unwrap().node_id;
    let last = controls.last().unwrap().node_id;
    assert_ne!(first, last);
    page.click_text("Name");
    page.wait_for(|_, s| s.dom_focus == Some(first));
    page.frame(Vec::new());
    assert_eq!(page.session.focused_control, Some(first));
    page.key(egui::Key::A, Some("a"));
    page.key(egui::Key::Tab, None);
    page.wait_for(|_, s| s.dom_focus == Some(last));
    page.frame(Vec::new());
    assert_eq!(page.session.focused_control, Some(last));
    page.key(egui::Key::B, Some("b"));
    page.key_with_modifiers(egui::Key::Tab, None, egui::Modifiers::SHIFT);
    page.wait_for(|_, s| s.dom_focus == Some(first));
    page.frame(Vec::new());
    assert_eq!(page.session.input_buffer, Some((first, "a".into())));
    page.wait_for(|_, s| {
        matches!(&s.state, SessionState::Ready(p)
        if p.title.as_deref() == Some("first:a|next:b"))
    });
}

#[test]
fn rendered_page_focus_never_takes_keys_from_browser_chrome() {
    let mut page = TestPage::open(
        r#"<body>
      <input id="f" onkeydown="document.title = 'leaked'">
      <button onclick="document.getElementById('f').focus()">Focus</button>
      <script>document.getElementById('f').oninput = function() { document.title = this.value; };</script>
    </body>"#,
    );
    let controls = &page
        .session
        .layout_cache
        .as_ref()
        .unwrap()
        .layout
        .form_controls;
    let first = controls[0].node_id;
    let button = controls[1].node_id;
    page.session
        .event_sender()
        .unwrap()
        .send(UiEvent::Click {
            node_id: button,
            x: 1.0,
            y: 1.0,
        })
        .unwrap();
    page.wait_for(|_, s| s.dom_focus == Some(first));
    let key = |pressed| egui::Event::Key {
        key: egui::Key::X,
        physical_key: Some(egui::Key::X),
        pressed,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    };
    page.render(
        vec![key(true), egui::Event::Text("x".into()), key(false)],
        1.0,
        true,
    );
    page.frame(Vec::new());
    assert!(page.session.focused_control.is_none());
    assert!(page.session.input_buffer.is_none());
    page.session
        .event_sender()
        .unwrap()
        .send(UiEvent::InputValue {
            node_id: first,
            value: "barrier".into(),
            commit: true,
        })
        .unwrap();
    page.wait_for(|_, s| {
        let SessionState::Ready(p) = &s.state else {
            return false;
        };
        assert!(!p.html.contains("value=\"x\""));
        assert_ne!(p.title.as_deref(), Some("leaked"));
        p.title.as_deref() == Some("barrier")
    });
}

#[test]
fn rendered_dropdown_uses_option_identity_and_skips_disabled_groups() {
    let mut page = TestPage::open(
        r#"<form action="/search">
      <select name="lang" onchange="document.title = this.selectedIndex + '-' + this.value">
        <option value="old">Polish</option>
        <optgroup disabled><option value="blocked">Other</option></optgroup>
        <option label="Polish" value="pl">Different text</option>
        <option value="pl">Another label</option>
      </select>
      <button>Go</button>
    </form>"#,
    );
    let select = &page
        .session
        .layout_cache
        .as_ref()
        .unwrap()
        .layout
        .form_controls[0];
    let id = select.node_id;
    assert_eq!(select.options[2].label, "Polish");
    assert!(select.options[1].disabled);
    page.click(egui::pos2(select.x + 5.0, select.y + select.h / 2.0));
    page.key(egui::Key::ArrowDown, None);
    page.key(egui::Key::Enter, None);
    page.wait_for(
        |_, s| matches!(&s.state, SessionState::Ready(p) if p.title.as_deref() == Some("2-pl")),
    );
    page.session
        .event_sender()
        .unwrap()
        .send(UiEvent::SubmitForm { node_id: id })
        .unwrap();
    page.wait_for(|poll, _| {
        matches!(poll, Poll::Navigate(nav)
        if nav.url == "https://example.test/search?lang=pl")
    });
}

#[test]
fn rendered_multiple_select_stays_open_and_toggles_exact_options() {
    let mut page = TestPage::open(
        r#"<form action="/pick">
      <select name="tags" multiple onchange="document.title = this.selectedOptions.length + '-' + this.value">
        <option value="a">Alpha</option>
        <option value="b">Beta</option>
        <option value="c" disabled>Gamma</option>
      </select>
    </form>"#,
    );
    let select = &page
        .session
        .layout_cache
        .as_ref()
        .unwrap()
        .layout
        .form_controls[0];
    let id = select.node_id;
    assert_eq!(select.value, "0 selected");
    page.click(egui::pos2(select.x + 5.0, select.y + select.h / 2.0));
    page.key(egui::Key::Space, None);
    page.wait_for(
        |_, s| matches!(&s.state, SessionState::Ready(p) if p.title.as_deref() == Some("1-a")),
    );
    page.key(egui::Key::End, None);
    page.key(egui::Key::Space, None);
    page.wait_for(
        |_, s| matches!(&s.state, SessionState::Ready(p) if p.title.as_deref() == Some("2-a")),
    );
    page.frame(Vec::new());
    assert_eq!(
        page.session
            .layout_cache
            .as_ref()
            .unwrap()
            .layout
            .form_controls[0]
            .value,
        "2 selected"
    );
    page.key(egui::Key::Home, None);
    page.key(egui::Key::Space, None);
    page.wait_for(
        |_, s| matches!(&s.state, SessionState::Ready(p) if p.title.as_deref() == Some("1-b")),
    );
    page.key(egui::Key::Escape, None);
    page.session
        .event_sender()
        .unwrap()
        .send(UiEvent::SubmitForm { node_id: id })
        .unwrap();
    page.wait_for(|poll, _| {
        matches!(poll, Poll::Navigate(nav)
        if nav.url == "https://example.test/pick?tags=b")
    });
}

#[test]
fn rendered_existing_editor_stops_accepting_text_when_the_toolbar_gets_focus() {
    let mut page = TestPage::open(r#"<input onchange="document.title = this.value">"#);
    let control = &page
        .session
        .layout_cache
        .as_ref()
        .unwrap()
        .layout
        .form_controls[0];
    page.click(egui::pos2(control.x + 5.0, control.y + control.h * 0.5));
    page.key(egui::Key::A, Some("a"));
    page.render(vec![egui::Event::Text("private".into())], 1.0, true);
    assert!(page.session.focused_control.is_none());
    page.wait_for(|_, s| {
        let SessionState::Ready(p) = &s.state else {
            return false;
        };
        assert!(!p.html.contains("private"));
        p.title.as_deref() == Some("a")
    });
}

#[test]
fn rendered_keyboard_can_change_a_closed_select_without_scrolling() {
    let mut page = TestPage::open(
        r#"<select id="lang" onchange="document.title = this.value">
        <option value="first">First</option>
        <optgroup disabled><option value="skip">Skip</option></optgroup>
        <option value="last">Last</option>
      </select>
      <div style="height:1400px">Tall page</div>
      <script>document.getElementById('lang').focus();</script>"#,
    );
    page.wait_for(|_, s| s.dom_focus.is_some());
    page.frame(Vec::new());
    for (key, title) in [(egui::Key::ArrowDown, "last"), (egui::Key::Home, "first")] {
        page.key(key, None);
        page.wait_for(|_, s| {
            matches!(&s.state, SessionState::Ready(p)
            if p.title.as_deref() == Some(title))
        });
        page.frame(Vec::new());
        assert_eq!(page.session.scroll_offset, 0.0);
    }
}

#[test]
fn rendered_clipboard_rejects_load_synthetic_click_and_timer() {
    let mut page = TestPage::open(
        r#"<body>
          <span id="copy" onclick="navigator.clipboard.writeText('sample').catch(denied)">Copy</span>
          <span onclick="setTimeout(ask, 0)">Later</span>
          <script>
            var count = 0;
            function denied(e) { document.title = e.name + '-' + (++count); }
            function ask() { navigator.clipboard.readText().catch(denied); }
            ask();
            document.getElementById('copy').click();
          </script>
        </body>"#,
    );
    page.wait_title("NotAllowedError-2");
    assert!(page.session.clipboard_request.is_none());
    page.click_text("Later");
    page.wait_title("NotAllowedError-3");
    assert!(page.session.clipboard_request.is_none());
    assert!(page.copies.is_empty());
}

#[test]
fn rendered_clipboard_writes_once_and_denies_an_inactive_tab() {
    let mut page = TestPage::open(
        r#"<body>
          <span onclick="copy()">Copy</span>
          <script>
            function copy() {
              navigator.clipboard.writeText('sample text').then(function() {
                document.title = 'copied';
              }).catch(function(e) { document.title = e.name; });
            }
          </script>
        </body>"#,
    );
    page.click_text("Copy");
    page.wait_for(|_, s| matches!(s.clipboard_request, Some((ClipboardRequest::Write(_), _))));
    page.frame(Vec::new());
    page.frame(Vec::new());
    page.wait_title("copied");
    assert_eq!(page.copies, ["sample text"]);
    page.click_text("Copy");
    page.wait_for(|_, s| s.clipboard_request.is_some());
    page.session.deactivate_input();
    page.frame(Vec::new());
    page.wait_title("NotAllowedError");
    assert_eq!(page.copies, ["sample text"]);
}

#[test]
fn rendered_clipboard_read_closes_on_escape_toolbar_or_timeout() {
    let mut page = TestPage::open(
        r#"<script>
          var count = 0;
          document.addEventListener('keydown', function(e) {
            if (e.key === 'Enter') navigator.clipboard.readText().catch(function(e) {
              document.title = e.name + '-' + (++count);
            });
          });
        </script>"#,
    );
    for n in 1..=3 {
        page.key(egui::Key::Enter, None);
        page.wait_for(|_, s| matches!(s.clipboard_request, Some((ClipboardRequest::Read, _))));
        page.frame(Vec::new());
        assert!(page.session.clipboard_request.is_some());
        match n {
            1 => page.key(egui::Key::Escape, None),
            2 => page.render(Vec::new(), 1.0, true),
            _ => {
                page.session.clipboard_request.as_mut().unwrap().1 -= Duration::from_secs(31);
                page.frame(Vec::new());
            }
        }
        assert!(page.session.clipboard_request.is_none());
        page.wait_title(&format!("NotAllowedError-{n}"));
    }
}

#[test]
fn rendered_clipboard_prompt_names_the_origin_and_shares_synthetic_text_once() {
    let mut page = TestPage::open(
        r#"<head><base href="https://assets.test/"></head><body>
          <span onclick="ask()">Paste</span>
          <script>
            function ask() {
              navigator.clipboard.readText().then(function(text) {
                navigator.clipboard.readText().catch(function(e) {
                  document.title = (text === 'sample "text"\nline') + '-' + e.name;
                });
              });
            }
          </script>
        </body>"#,
    );
    page.click_text("Paste");
    page.wait_for(|_, s| matches!(s.clipboard_request, Some((ClipboardRequest::Read, _))));
    // Exercise the real permission controls with a fake reader, never the system clipboard.
    page.session.clipboard_request.as_mut().unwrap().1 -= Duration::from_secs(1);
    let mut reads = 0;
    let mut prompt_frame = |events: Vec<egui::Event>| {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 500.0),
            )),
            events,
            ..Default::default()
        };
        let output = page.ctx.run_ui(input, |ui| {
            assert!(crate::pages::web::clipboard_ui(
                ui,
                &crate::theme::THEMES[0].palette,
                &mut page.session,
                false,
                || {
                    reads += 1;
                    Some("sample \"text\"\nline".into())
                },
            ));
        });
        let mut origin = false;
        let mut allow = None;
        for part in &output.shapes {
            if let egui::Shape::Text(text) = &part.shape {
                if text.galley.text().contains("https://example.test") {
                    origin = true;
                }
                if text.galley.text() == "Allow once" {
                    allow = Some(text.visual_bounding_rect().center());
                }
            }
        }
        output.drop_without_applying_deltas();
        assert!(origin, "show the document's origin, independent of <base>");
        allow.expect("allow button")
    };
    let pos = prompt_frame(Vec::new());
    for pressed in [true, false] {
        prompt_frame(vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
    }
    assert_eq!(reads, 1);
    assert!(page.session.clipboard_request.is_none());
    page.wait_title("true-NotAllowedError");
    assert!(page.session.clipboard_request.is_none());
}

#[test]
fn rendered_single_click_does_not_copy_a_letter_and_double_click_selects_the_word() {
    let mut page = TestPage::open("<p>Letters</p>");
    page.click_text("Letters");
    assert_eq!(page.session.selection, None);
    page.frame(vec![egui::Event::Copy]);
    assert!(page.copies.is_empty());

    page.click_text("Letters");
    assert!(page.session.selection.is_some());
    page.render(vec![egui::Event::Copy], 1.0, true);
    assert!(page.copies.is_empty(), "the browser has keyboard focus");
    page.frame(vec![egui::Event::Copy]);
    assert_eq!(page.copies, ["Letters"]);
    page.key(egui::Key::Escape, None);
    assert_eq!(page.session.selection, None);
}

#[test]
fn rendered_drag_copies_text_and_a_fresh_click_clears_the_selection() {
    let mut page = TestPage::open("<p>Example</p>");
    let layout = &page.session.layout_cache.as_ref().unwrap().layout;
    let (x, y, w, h) = layout
        .items
        .iter()
        .find(|it| matches!(it, foren_core::layout::Item::Text { text, .. } if text == "Example"))
        .unwrap()
        .bounds();
    let left = egui::pos2(x + 0.1, y + h / 2.0);
    let right = egui::pos2(x + w - 0.1, left.y);
    let primary = |pos, pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    page.frame(vec![egui::Event::PointerMoved(left), primary(left, true)]);
    assert!(page.session.selection.is_none());
    page.frame(vec![egui::Event::PointerMoved(right)]);
    page.frame(vec![primary(right, false)]);
    assert!(page.session.selection.is_some());
    page.key_with_modifiers(egui::Key::C, None, egui::Modifiers::CTRL);
    assert_eq!(page.copies, ["Example"]);
    page.click(left);
    assert!(page.session.selection.is_none());
    page.frame(vec![egui::Event::Copy]);
    assert_eq!(page.copies, ["Example"]);
}

#[test]
fn rendered_focused_text_is_painted_once_and_stays_inside_the_control() {
    for markup in [
        r#"<input value="Sample" style="padding:6px 12px; width:180px">"#,
        r#"<textarea rows="2" style="padding:6px 12px; width:180px">Sample
second line</textarea>"#,
    ] {
        let mut page = TestPage::open(markup);
        let control = &page
            .session
            .layout_cache
            .as_ref()
            .unwrap()
            .layout
            .form_controls[0];
        let bounds = egui::Rect::from_min_size(
            egui::pos2(control.x, control.y),
            egui::vec2(control.w, control.h),
        );
        let original = page
            .painted_text
            .iter()
            .find(|(t, _, _)| t == "Sample")
            .unwrap()
            .1;
        page.click(bounds.center());
        page.frame(Vec::new());
        assert!(page.session.focused_control.is_some());
        let visible: Vec<_> = page
            .painted_text
            .iter()
            .filter(|(t, _, _)| t.contains("Sample"))
            .collect();
        assert_eq!(visible.len(), 1, "duplicate form text: {visible:?}");
        let (_, rect, clip) = visible[0];
        assert!(
            (rect.left() - original.left()).abs() <= 1.0,
            "text shifted: {rect:?}, {original:?}"
        );
        assert!(
            bounds.expand(1.0).contains_rect(*clip),
            "field {bounds:?}, clip {clip:?}"
        );
        page.key(egui::Key::Escape, None);
        page.frame(Vec::new());
        assert!(page.session.focused_control.is_none());
        assert_eq!(
            page.painted_text
                .iter()
                .filter(|(t, _, _)| t == "Sample")
                .count(),
            1
        );
    }
}

#[test]
fn rendered_first_click_places_the_caret_where_the_user_clicked() {
    for markup in [
        r#"<input value="orning">"#,
        r#"<textarea>orning
notes</textarea>"#,
    ] {
        let mut page = TestPage::open(markup);
        let control = &page
            .session
            .layout_cache
            .as_ref()
            .unwrap()
            .layout
            .form_controls[0];
        let first = egui::pos2(
            control.x + control.content_offset.0 + 0.1,
            control.y + control.content_offset.1 + 6.0,
        );
        page.click(first);
        page.key(egui::Key::M, Some("M"));
        let value = &page.session.input_buffer.as_ref().unwrap().1;
        assert!(
            value.starts_with("Morning"),
            "value after typing was {value:?}"
        );
    }
}

#[test]
fn rendered_long_textarea_scrolls_inside_its_own_bounds() {
    let mut page = TestPage::open(
        r#"<textarea rows="2">One
Two
Three</textarea><div style="height:1200px">End</div>"#,
    );
    assert!(!page.painted_text.iter().any(|(t, _, _)| t == "Three"));
    let c = &page
        .session
        .layout_cache
        .as_ref()
        .unwrap()
        .layout
        .form_controls[0];
    let bottom = c.y + c.h;
    page.click(egui::pos2(c.x + 12.0, c.y + 8.0));
    let lines = "Alpha\nBeta\nGamma\nDelta\nEpsilon\nZeta\nEta";
    page.frame(vec![egui::Event::Paste(lines.to_owned())]);
    for _ in 0..4 {
        page.frame(Vec::new());
    }
    let (_, rect, clip) = page
        .painted_text
        .iter()
        .find(|(t, _, _)| t.contains("Epsilon"))
        .expect("live multiline editor");
    assert!(
        clip.bottom() <= bottom + 1.0,
        "clip {clip:?}, field ends at {bottom}"
    );
    assert!(
        rect.top() < clip.top(),
        "scroll should follow the caret {rect:?}, {clip:?}"
    );
    assert_eq!(page.session.scroll_offset, 0.0);
}

#[test]
fn rendered_double_click_in_editor_does_not_also_select_the_text_beneath_it() {
    let mut page = TestPage::open(r#"<input value="Sample">"#);
    page.click_text("Sample");
    page.click_text("Sample");
    assert!(page.session.focused_control.is_some());
    assert!(
        page.session.selection.is_none(),
        "the native editor owns this selection"
    );
    page.frame(vec![egui::Event::Copy]);
    assert_eq!(page.copies, ["Sample"]);
}

impl TestPage {
    fn shows(&self, word: &str) -> bool {
        self.session.layout_cache.as_ref().unwrap().layout.items.iter().any(
            |i| matches!(i, foren_core::layout::Item::Text { text, .. } if text == word)
        )
    }

    fn wait_visibility(&mut self, word: &str, visible: bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            self.session.poll();
            self.frame(Vec::new());
            if self.shows(word) == visible { return; }
            assert!(std::time::Instant::now() < deadline, "visibility of {word} never became {visible}");
            thread::sleep(Duration::from_millis(2));
        }
    }
}

#[test]
fn rendered_details_disclose_only_the_first_heading_and_keep_nested_state() {
    let mut page = TestPage::open(r#"
        <details>Before<summary><span>Outside</span></summary>After
          <summary>Another</summary>
          <details><summary>Inside</summary><p>Secret</p></details>
        </details><p>End</p>"#);
    assert!(page.shows("Outside") && page.shows("End"));
    assert!(!page.shows("Before") && !page.shows("Inside") && !page.shows("Another"));
    page.click_text("Outside");
    page.wait_visibility("Inside", true);
    assert!(page.shows("Before") && page.shows("After") && !page.shows("Secret"));
    page.click_text("Another");
    page.click_text("Inside");
    page.wait_visibility("Secret", true);
    page.click_text("Outside");
    page.wait_visibility("Secret", false);
    page.click_text("Outside");
    page.wait_visibility("Secret", true);
}

#[test]
fn rendered_details_keyboard_skips_hidden_controls_and_handles_fallback_heading() {
    let mut page = TestPage::open(r#"
        <details><summary>First</summary><input placeholder="Hidden"></details>
        <details><p>Surprise</p></details>"#);
    assert!(page.shows("Details"));
    let tab = egui::Key::Tab;
    page.key(tab, None);
    page.wait_for(|_,s| s.dom_focus.is_some());
    let first = page.session.dom_focus;
    page.key(tab, None);
    page.wait_for(|_,s| s.dom_focus.is_some() && s.dom_focus != first);
    page.key(egui::Key::Space, Some(" "));
    page.wait_visibility("Surprise", true);
    page.key(egui::Key::Enter, None);
    page.wait_visibility("Surprise", false);
    page.key_with_modifiers(tab, None, egui::Modifiers::SHIFT);
    page.wait_for(|_,s| s.dom_focus == first);
    page.key(egui::Key::Enter, None);
    page.wait_visibility("Hidden", true);
    page.click_text("Details");
    page.wait_visibility("Surprise", true);
}

#[test]
fn rendered_details_group_excludes_peers_and_respects_canceled_clicks() {
    let mut page = TestPage::open(r#"
        <details name="set" id="a" open><summary>One</summary>Alpha</details>
        <div><details name="set" id="b" open><summary>Two <span onclick="event.preventDefault();document.title='stopped'">Block</span></summary>Beta</details></div>
        <script>
        var a=document.getElementById('a'), b=document.getElementById('b');
        b.ontoggle = function(e) {
            document.title = [e.oldState, e.newState, a.open, b.open, b.matches(':open')].join('/');
        };
        </script>"#);
    assert!(page.shows("Alpha") && !page.shows("Beta"));
    page.click_text("Block");
    page.wait_title("stopped");
    page.frame(Vec::new());
    assert!(!page.shows("Beta"));
    page.click_text("Two");
    page.wait_title("closed/open/false/true/true");
    page.wait_visibility("Beta", true);
    assert!(!page.shows("Alpha"));
    page.click_text("One");
    page.wait_title("open/closed/true/false/false");
    page.wait_visibility("Alpha", true);
    assert!(!page.shows("Beta"));
}

#[test]
fn rendered_details_fragment_reveals_nested_target_and_scrolls_after_layout() {
    let mut page = TestPage::open(r#"
        <div style="height:920px"></div>
        <details><summary>Outer</summary>
          <details><summary>Nested</summary>
            <p id="a b">Result</p>
          </details>
        </details><div style="height:920px"></div>"#);
    assert!(!page.shows("Result"));
    assert!(page.session.jump_to_fragment("https://example.test/#a%20b"));
    page.frame(Vec::new());
    page.wait_visibility("Result", true);
    page.frame(Vec::new());
    assert!(page.session.scroll_offset > 900.0);
    assert!(page.painted_text.iter().any(|(word,r,_)|word=="Result" && r.center().y < 100.0));
}

impl TestPage {
    fn color_of(&self, word: &str) -> Color {
        self.session.layout_cache.as_ref().unwrap().layout.items.iter().find_map(|it| match it {
            foren_core::layout::Item::Text { text, color, .. } if text == word => Some(*color),
            _ => None,
        }).unwrap_or_else(|| panic!("missing visible {word}"))
    }

    fn pointer_button(&mut self, pos: egui::Pos2, pressed: bool) {
        self.frame(vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton {
            pos, pressed, button:egui::PointerButton::Primary, modifiers:egui::Modifiers::NONE,
        }]);
    }
}

#[test]
fn rendered_css_and_dom_agree_on_pointer_keyboard_and_nested_state() {
    let mut page = TestPage::open(r#"
        <style>
          #row, #row summary {color: #010203}
          #row:focus-within .status {color: #112233}
          #row summary:focus {color: #123456}
          #row summary:is(:focus-visible) {color: #234567}
          #row summary:active {color: #345678}
          #row:open summary {background: #e8ffe8}
        </style>
        <details id="row" open>
          <summary><span>Trigger</span></summary>
          <div class="status">Content</div>
        </details><input placeholder="Field">
        <script>
          var row=document.getElementById('row'), s=row.querySelector('summary');
          s.onclick=function(e){e.preventDefault()};
          s.onpointerdown=function(e){document.title = 'down/'+e.target.matches(':active')+'/'+row.matches(':active')};
          s.onpointerup=function(e){document.title = 'up/'+row.matches(':active')+'/'+row.matches(':focus-within')+'/'+s.matches(':focus-visible')+'/'+s.matches(':hover')};
          s.onkeydown=function(e){document.title = 'key/'+s.matches(':focus-visible')};
          s.onblur=function(e){document.title='blur/'+s.matches(':focus')};
        </script>"#);
    let pos = page.painted_text.iter().find(|(t,_,_)| t=="Trigger").unwrap().1.center();
    assert_eq!(page.color_of("Trigger"), Color::rgb(1,2,3));
    page.pointer_button(pos,true);
    page.wait_title("down/true/true");
    page.wait_for(|_,s| s.dom_focus.is_some());
    page.frame(Vec::new());
    assert_eq!(page.color_of("Trigger"), Color::rgb(0x34,0x56,0x78));
    assert_eq!(page.color_of("Content"), Color::rgb(0x11,0x22,0x33));
    page.pointer_button(pos,false);
    page.wait_title("up/false/true/false/true");
    page.frame(Vec::new());
    assert_eq!(page.color_of("Trigger"), Color::rgb(0x12,0x34,0x56));
    page.key(egui::Key::ArrowRight,None);
    page.wait_title("key/true");
    page.frame(Vec::new());
    assert_eq!(page.color_of("Trigger"), Color::rgb(0x23,0x45,0x67));
    let field = page.session.layout_cache.as_ref().unwrap().layout.form_controls[0].node_id;
    page.key(egui::Key::Tab,None);
    page.wait_title("blur/false");
    // Focus is sent after the snapshot containing the blur listener's title.
    page.wait_for(|_,s|s.dom_focus==Some(field));
    page.frame(Vec::new());
    assert_eq!(page.color_of("Content"), Color::rgb(1,2,3));
}

#[test]
fn rendered_target_switches_between_encoded_ids_and_named_anchors() {
    let mut page=TestPage::open(r##"
        <style>
          p,a {color:#010203}
          :is(p,a):target {color:#0033cc}
        </style>
        <a name="a b">Legacy</a>
        <p id="a b">First</p><p id="a b">Second</p>
        <a name="café">Cafe</a>
        <script>
          window.onhashchange=function(){
            var target=document.querySelector(':target');
            document.title = target ? target.textContent : 'empty';
          };
        </script>"##);
    for (hash,title) in [("#a%20b","First"),("#caf%C3%A9","Cafe"),("","empty")] {
        assert!(page.session.jump_to_fragment(&format!("https://example.test/{hash}")));
        page.wait_title(title);
        page.frame(Vec::new());
        for word in ["First","Second","Legacy","Cafe"] {
            let expected = if word==title {Color::rgb(0,51,204)} else {Color::rgb(1,2,3)};
            assert_eq!(page.color_of(word),expected,"{hash} {word}");
        }
    }
}

#[test]
fn rendered_details_script_mutations_coalesce_and_nested_links_do_not_toggle() {
    let mut page=TestPage::open(r##"
        <style>details:open summary{color:#2468ac}</style>
        <details id="d"><summary>Toggle <a href="/info">Info</a></summary>Panel</details>
        <script>
          var d=document.getElementById("d"), changes=0;
          d.addEventListener('toggle',function(e) {
            document.title=[++changes,e instanceof ToggleEvent,e.oldState,e.newState,e.bubbles,e.cancelable].join('/');
          });
          d.setAttribute('open','');
          d.removeAttribute('open');
          d.open=true;
        </script>"##);
    page.wait_title("1/true/closed/open/false/false");
    page.frame(Vec::new());
    assert_eq!(page.color_of("Toggle"),Color::rgb(0x24,0x68,0xac));
    page.click_text("Info");
    page.wait_for(|poll,_|matches!(poll, Poll::Navigate(nav) if nav.url=="https://example.test/info"));
    page.frame(Vec::new());
    assert!(page.shows("Panel"));
    page.click_text("Toggle");
    page.wait_title("2/true/open/closed/false/false");
    page.wait_visibility("Panel",false);
}

#[test]
fn rendered_static_links_tab_in_order_scroll_and_activate_against_document_base() {
    let mut page=TestPage::open(r##"
        <head><base href="/docs/"><style>
            :focus-visible { color: #3366ff }
            #skip { display:none }
            a {display:block}
        </style></head>
        <a href="intro">Intro</a>
        <a id="skip" tabindex="1" href="skip">Skip</a>
        <a tabindex="-1" href="omit">Omit</a>
        <div style="height:920px"></div>
        <a tabindex="2" href="next"><span>Next</span></a>
        <div style="height:270px"></div>"##);
    assert!(page.session.event_sender().is_none());
    page.key(egui::Key::Tab,None);
    page.frame(Vec::new());
    assert!(page.session.dom_focus.is_some());
    assert_eq!(page.color_of("Next"),Color::rgb(51,102,255));
    assert!(page.session.scroll_offset > 400.0);
    page.key(egui::Key::Tab,None);
    page.frame(Vec::new());
    assert_eq!(page.color_of("Intro"),Color::rgb(51,102,255));
    assert!(page.session.scroll_offset < 16.0);
    page.key_with_modifiers(egui::Key::Tab,None,egui::Modifiers::SHIFT);
    page.frame(Vec::new());
    assert_eq!(page.color_of("Next"),Color::rgb(51,102,255));
    page.key(egui::Key::Enter,None);
    assert!(matches!(page.actions.as_slice(), [crate::app::Action::Navigate(url)] if url=="https://example.test/docs/next"),"{:?}",page.actions);
}

#[test]
fn rendered_hidden_or_inert_controls_cannot_intercept_the_tab_order() {
    let mut page=TestPage::open(r#"
        <input style="visibility:hidden" tabindex=1>
        <div inert><button tabindex=2>Inactive</button></div>
        <div hidden><input tabindex=3></div>
        <details><summary>Heading</summary><input id="hidden" tabindex=4></details>
        <a href="/start" tabindex=5><span>First</span></a>
        <script>
         document.getElementById('hidden').focus();
         document.title = document.querySelector(':focus') ? 'wrong' : 'ready';
         document.addEventListener('focusin',function(e) { document.title = 'focus-'+e.target.localName; });
        </script>"#);
    page.wait_title("ready");
    page.key(egui::Key::Tab,None);
    page.wait_title("focus-a");
    page.frame(Vec::new());
    page.key(egui::Key::Enter,None);
    page.wait_for(|poll,_|matches!(poll, Poll::Navigate(nav) if nav.url=="https://example.test/start"));
    page.key(egui::Key::Tab,None);
    page.wait_title("focus-summary");
}

#[test]
fn rendered_collapsing_a_focused_editor_blurs_and_keeps_its_value() {
    let mut page=TestPage::open(r#"
        <details id="d" open><summary>Heading</summary>
          <input id="field" placeholder="Type" tabindex=1>
        </details>
        <script>
          var field=document.getElementById('field'),d=document.getElementById('d');
          field.onkeydown=function(e){ if(e.key==='Escape') d.open=false; };
          field.onblur=function(){ document.title='blur/'+this.value; };
          d.ontoggle=function(){ if(d.open) document.title = 'reopen/'+field.value; };
        </script>"#);
    page.key(egui::Key::Tab,None);
    page.wait_for(|_,s|s.dom_focus.is_some());
    page.frame(Vec::new());
    page.key(egui::Key::A,Some("a"));
    page.wait_for(|_,s| matches!(&s.state,SessionState::Ready(p) if p.html.contains("value=\"a\"")));
    page.key(egui::Key::Escape,None);
    page.wait_title("blur/a");
    page.wait_for(|_,s|s.dom_focus.is_none());
    page.frame(Vec::new());
    assert!(page.session.focused_control.is_none());
    page.key(egui::Key::Z,Some("z"));
    page.click_text("Heading");
    page.wait_title("reopen/a");
}

#[test]
fn rendered_static_keyboard_skips_inert_and_hidden_links_and_honors_chrome() {
    let mut page=TestPage::open(r#"
        <a style="visibility:hidden" href="/invisible">Hidden</a>
        <section inert><a href="/inactive">Inert</a></section>
        <div tabindex="0">Stop</div>
        <a href="/visible"><b>Visible</b></a>"#);
    let tab = |pressed| egui::Event::Key { key:egui::Key::Tab, physical_key:None,
        pressed, repeat:false, modifiers:egui::Modifiers::NONE };
    page.render(vec![tab(true),tab(false)],1.0,true);
    assert!(page.session.dom_focus.is_none());
    page.key(egui::Key::Tab,None);
    assert!(page.session.dom_focus.is_some());
    page.key(egui::Key::Enter,None);
    assert!(page.actions.is_empty());
    page.key(egui::Key::Tab,None);
    page.key(egui::Key::Enter,None);
    assert!(matches!(page.actions.as_slice(), [crate::app::Action::Navigate(url)] if url=="https://example.test/visible"));
    page.key(egui::Key::Tab,None);
    assert!(page.session.dom_focus.is_none());
}

#[test]
fn rendered_pointer_cancel_releases_pressed_styles_on_static_pages() {
    let mut page=TestPage::open(r#"
        <style>
          #row {color:#000000}
          #row:active {color:#112233}
        </style>
        <div id="row"><span>Press</span></div>"#);
    let pos=page.painted_text.iter().find(|(t,_,_)|t=="Press").unwrap().1.center();
    page.pointer_button(pos,true);
    page.frame(Vec::new());
    assert_eq!(page.color_of("Press"), Color::rgb(17,34,51));
    page.frame(vec![egui::Event::PointerGone]);
    page.frame(Vec::new());
    assert_eq!(page.color_of("Press"), Color::rgb(0,0,0));
    page.pointer_button(pos,true);
    page.session.deactivate_input();
    page.frame(Vec::new());
    assert_eq!(page.color_of("Press"), Color::rgb(0,0,0));
}

#[test]
fn rendered_find_counts_a_phrase_once_across_formatting_and_wraps() {
    let mut page=TestPage::open(r#"
        <p>Blue <strong>mountain</strong> trail</p>
        <div style="height:920px"></div>
        <p style="width:91px">Blue mountain <em>trail</em></p>
        <div style="height:610px"></div>"#);
    page.find.open=true;
    page.find.query="blue mountain trail".to_owned();
    page.frame(Vec::new());
    assert_eq!(page.find.match_count,2);
    assert_eq!(page.find.active,0);
    page.find.active=1;
    page.frame(Vec::new());
    assert!(page.session.scroll_offset > 700.0);
    page.frame(Vec::new());
    assert_eq!(page.find.match_count,2);
    page.find.query="MOUNTAiN".to_owned();
    page.frame(Vec::new());
    assert_eq!(page.find.match_count,2);
    assert_eq!(page.find.active,0);
    assert_eq!(page.session.scroll_offset,0.0);
}

#[test]
fn rendered_find_matches_one_word_split_over_inline_elements() {
    let mut page=TestPage::open("<p>Wro<span>cła</span>w &nbsp; Sta<b>re</b> Miasto</p>");
    page.find.open=true;
    for query in ["wrocław","WROCŁAW STARE","stare miasto","cław stare mia"] {
        page.find.query=query.to_owned();
        page.frame(Vec::new());
        assert_eq!(page.find.match_count,1,"{query}");
    }
}

#[test]
fn rendered_details_empty_summary_marker_opens_and_closes_with_a_click() {
    let mut page=TestPage::open("<details><summary></summary>Answer</details>");
    let layout=&page.session.layout_cache.as_ref().unwrap().layout;
    let marker=layout.items.iter().find_map(|i| match i {
        foren_core::layout::Item::Vector{ops,..}=> match ops.as_slice() {
            [foren_core::layout::VectorOp::Polygon{points,..}]=>Some(egui::pos2(
                points.iter().map(|p|p.0).sum::<f32>()/points.len() as f32,
                points.iter().map(|p|p.1).sum::<f32>()/points.len() as f32,
            )),
            _=>None,
        },
        _=>None,
    }).expect("disclosure marker");
    page.click(marker);
    page.wait_visibility("Answer",true);
    page.click(marker);
    page.wait_visibility("Answer",false);
}

#[test]
fn rendered_details_repeated_link_reopens_without_a_second_hashchange() {
    let mut page=TestPage::open(r##"
        <a href="#answer">Jump</a>
        <details id="panel"><summary>Toggle</summary><p id="answer">Result</p></details>
        <script>
            var changes=0, toggles=0;
            window.onhashchange = function(){changes++;};
            document.getElementById('panel').ontoggle = function(e){
                document.title=[++toggles,e.newState,changes].join('|');
            };
        </script>"##);
    let url="https://example.test/#answer";
    page.click_text("Jump");
    page.wait_for(|poll,_|matches!(poll, Poll::Navigate(nav) if nav.url==url));
    assert!(page.session.jump_to_fragment(url));
    page.wait_title("1|open|1");
    page.wait_visibility("Result",true);
    page.click_text("Toggle");
    page.wait_title("2|closed|1");
    page.wait_visibility("Result",false);
    page.click_text("Jump");
    page.wait_for(|poll,s|{
        assert!(!matches!(poll,Poll::Navigate(_)), "repeated link must keep this document");
        matches!(&s.state,SessionState::Ready(p) if p.title.as_deref()==Some("3|open|1"))
    });
    page.wait_visibility("Result",true);
}

#[test]
fn rendered_hidden_fragment_does_not_scroll_on_unrelated_later_changes() {
    let mut page=TestPage::open(r#"
        <button onclick="document.getElementById('hidden').style.display='block';document.title='ready'">Show</button>
        <div style="height:900px"></div>
        <p id="hidden" style="display:none">Answer</p><div style="height:520px"></div>"#);
    assert!(page.session.jump_to_fragment("https://example.test/#hidden"));
    page.frame(Vec::new());
    assert!(page.session.requested_fragment.is_none());
    page.click_text("Show");
    page.wait_title("ready");
    page.wait_visibility("Answer",true);
    assert_eq!(page.session.scroll_offset,0.0);
}
