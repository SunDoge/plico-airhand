use super::*;
use plico_renderer::{UiEvent, Widget};

#[test]
fn multiple_terminals_require_a_choice_and_resume_from_zero() {
    let link =
        Arc::new(airhand_link::net::LinkConfig::new("127.0.0.1:1", "", "test", "Linux").unwrap());
    let hub = crate::remote::ControllerHub::new(link, airhand_link::secure::Identity::generate())
        .unwrap();
    let mut session = Session::new(
        "482913".into(),
        hub.terminal_transport(),
        ConnectOptions::default(),
        Arc::new(|| {}),
    );
    session.on_message(
        Message::Event(SessionEvent::TerminalAvailable {
            terminals: vec![
                AvailableTerminal {
                    number: 1,
                    token: "first".into(),
                },
                AvailableTerminal {
                    number: 2,
                    token: "second".into(),
                },
            ],
        }),
        Lang::En,
    );
    session.open_terminal();
    assert!(session.phase == Phase::Choosing);
    assert!(session.resume.is_none());
    session.choose_terminal(Some(2));
    assert!(session.phase == Phase::Choosing);
    session.choose_terminal(Some(1));
    let resume = session.resume.as_ref().unwrap();
    assert_eq!(resume.token, "second");
    assert_eq!(resume.offset, 0);
    assert!(session.terminal_choices().is_empty());
}

fn wait_until(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready() {
        assert!(Instant::now() < deadline, "terminal smoke test timed out");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
#[ignore = "requires a local relay and an isolated Airhand config with terminal_shell = /bin/sh"]
fn loopback_terminal_input_resize_and_resume() {
    let address: std::net::SocketAddr = std::env::var("PLICO_AIRHAND_TEST_RELAY")
        .expect("local test relay address")
        .parse()
        .unwrap();
    assert!(address.ip().is_loopback());
    let link = Arc::new(
        airhand_link::net::LinkConfig::new(address.to_string(), "", "terminal test", "Linux")
            .unwrap(),
    );
    let host = crate::host::HostBackend::new(link.clone());
    let hub = crate::remote::ControllerHub::new(link, host.controller_identity()).unwrap();
    let signal = hub.open_session().unwrap();
    wait_until(|| {
        let info = host.snapshot();
        info.online
            && info.code.is_some()
            && info.pairing.is_some()
            && signal.snapshot().server_online
    });

    let info = host.snapshot();
    let mut session = Session::start(
        format!("{:06}", info.code.unwrap()),
        hub.terminal_transport(),
        ConnectOptions {
            terminal: true,
            pairing: info.pairing,
            ..Default::default()
        },
        Arc::new(|| {}),
    );
    wait_until(|| {
        session.poll(crate::i18n::Lang::En);
        assert!(
            session.phase != Phase::Failed,
            "{:?}: {:?}",
            session.problem,
            session.message
        );
        session.phase == Phase::Open
    });

    session.set_size(TermSize { cols: 92, rows: 26 });
    session.poll(crate::i18n::Lang::En);
    let _ = session.grid.handle_event(&UiEvent::Paste(
        "PLICOTEST=terminal_ok; printf 'plico_%s size=%s\\n' \"$PLICOTEST\" \"$(stty size)\"\n"
            .into(),
    ));
    session.flush_input();
    wait_until(|| {
        session.poll(crate::i18n::Lang::En);
        (0..24).any(|row| {
            session
                .grid
                .visible_line(row)
                .contains("plico_terminal_ok size=26 92")
        })
    });

    let old_token = session.resume.as_ref().unwrap().token.clone();
    // Simulate reconnect before the old transport notices the loss.
    // Disconnecting the old link normally first asks the host to reap the shell.
    let old_connection = session.connection.take().unwrap();
    session.connect();
    wait_until(|| {
        session.poll(crate::i18n::Lang::En);
        assert!(
            session.phase != Phase::Failed,
            "{:?}: {:?}",
            session.problem,
            session.message
        );
        session.phase == Phase::Open
    });
    assert_eq!(session.resume.as_ref().unwrap().token, old_token);
    drop(old_connection);
    use plico_renderer::{
        FrameSource, Modifiers, Point, PointerButton, PointerEvent, PointerPhase, TextContext,
    };
    let app = crate::Application::default();
    let pane = app.terminal.clone();
    let code = session.code.clone();
    pane.borrow_mut().sessions.push(session);
    pane.borrow_mut().select(&code);
    let mut source = crate::CloseAwareSurfaceSource::new(
        app,
        crate::remote::SwitchingRemoteSurface::preview_enhanced(crate::remote::EnhanceLevel::Off),
    );
    let mut text = TextContext::new();
    let mut scene = plico_renderer::Scene::new();
    source
        .render_frame(&mut scene, &mut text, (980, 720), 1.)
        .unwrap();
    let [width, height] = pane.borrow().viewport;
    assert!(width > 500. && height > 300.);
    let top = 720. - height;
    let position = Point {
        x: 20.,
        y: f64::from(top) + 20.,
    };
    for (phase, buttons) in [(PointerPhase::Down, 1), (PointerPhase::Up, 0)] {
        source.handle_event(UiEvent::Pointer(PointerEvent {
            phase,
            position,
            buttons,
            button: Some(PointerButton::Primary),
            modifiers: Modifiers::empty(),
            properties: Default::default(),
        }));
    }
    assert!(
        source
            .handle_event(UiEvent::Paste(
                "printf 'plico_%s_resumed\\n' $PLICOTEST\n".into(),
            ))
            .handled
    );
    wait_until(|| {
        source.poll_async();
        let pane = pane.borrow();
        let session = pane.current().unwrap();
        (0..session.size.rows as usize).any(|row| {
            session
                .grid
                .visible_line(row)
                .contains("plico_terminal_ok_resumed")
        })
    });

    source.inner.update(|app| {
        app.details.lang = crate::i18n::Lang::En;
        app.code = "987654".into();
        app.pairing = "654321".into();
        app.terminal.borrow_mut().shown = false;
    });
    source
        .render_frame(&mut scene, &mut text, (980, 720), 1.)
        .unwrap();
    let device = source
        .inner
        .view()
        .saved_devices
        .iter()
        .find(|device| device.code == code)
        .expect("an authenticated terminal is saved in My devices");
    let label = format!("Open terminal for {}", crate::device_title(device));
    let target = source
        .inner
        .semantics()
        .node_by_role(plico_renderer::SemanticRole::Button, &label, None)
        .expect("the saved device exposes its terminal action")
        .id;
    assert!(source.handle_semantic_action(plico_renderer::SemanticAction::Click { target }));
    source
        .render_frame(&mut scene, &mut text, (980, 720), 1.)
        .unwrap();
    assert!(pane.borrow().shown);
    assert_eq!(pane.borrow().current().unwrap().code, code);
    assert_eq!(source.inner.view().code, "987654");
    assert_eq!(source.inner.view().pairing, "654321");
}
