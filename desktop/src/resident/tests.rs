use super::*;

#[test]
fn hidden_menu_wakes_the_window_for_interactive_actions_only() {
    let mut actions = Vec::new();
    for item in Readout::default().menu() {
        let id = match item {
            TrayItem::Action {
                enabled: true, id, ..
            }
            | TrayItem::Check {
                enabled: true, id, ..
            } => id,
            _ => continue,
        };
        let action = Action::from_id(&id).unwrap();
        actions.push((action, action.wakes_window()));
    }
    assert_eq!(
        actions,
        [
            (Action::Open, true),
            (Action::Ask, true),
            (Action::Activity, true),
            (Action::Halt, true),
            (Action::Privacy, false),
            (Action::Settings, true),
            (Action::Quit, false),
        ]
    );
    for id in ["summary", "health", "unknown", ""] {
        assert_eq!(Action::from_id(id), None);
    }
}

#[test]
fn privacy_hides_both_money_and_trends_on_every_surface() {
    let mut state = Readout::default();
    state.update("Week  +£7.00\n▁▄█", "Demo  •  Running", false);
    assert_eq!(state.title(), "Week  +£7.00");
    assert!(state.tooltip().contains("+£7.00"));
    assert!(!state.tooltip().contains("▁▄█"));
    assert!(state.menu().iter().any(|item| matches!(
        item, TrayItem::Action { enabled: false, label, .. } if label.contains("▁▄█")
    )));
    state.private = true;
    for value in [
        state.title().to_owned(),
        state.tooltip(),
        format!("{:?}", state.menu()),
    ] {
        assert!(!value.contains('£') && !value.contains("▁▄█"));
    }
    assert!(state.tooltip().contains("Demo  •  Running"));
    assert!(state.menu().iter().any(|item| matches!(
        item, TrayItem::Check { id, checked: true, .. } if id == "privacy"
    )));
    state.update("Week  -£2.00\n█▁", "Paper  •  Halted", true);
    assert!(!state.tooltip().contains('£'));
    assert!(state.tooltip().contains("Halted"));
    assert!(!format!("{:?}", state.menu()).contains("█▁"));
}

#[test]
fn unconfirmed_or_lost_tray_never_leaves_a_hidden_desktop() {
    for (host, request) in [
        (None, Some(rune::Shell::Quit)),
        (Some(false), Some(rune::Shell::Quit)),
        (Some(true), None),
    ] {
        let size = (120., 60.);
        let app = rune::AppSpec::without_init("Ballast", size, |_, _| rune::el())
            .with_state(host)
            .keep_running()
            .on_close_request(|host, tx| close(*host, tx));
        let mut rt = app.headless_runtime(size, rune::Env::default());
        rt.frame(0.);
        assert_eq!(rt.request_close(), CloseResponse::Close);
        assert_eq!(rt.take_shell_request(), request);
    }
}

#[test]
fn dropdown_sparkline_is_bounded_and_preserves_endpoints() {
    assert_eq!(with_chart("—".into(), &[]), "—");
    let points = (0..100).map(|i| (i, i.into())).collect::<Vec<_>>();
    let text = with_chart("+£7.00".into(), &points);
    let (title, line) = text.split_once('\n').unwrap();
    assert_eq!(title, "+£7.00");
    assert_eq!(line.chars().count(), 16);
    assert!(line.starts_with('▁') && line.ends_with('█'));
    assert_eq!(with_chart("£0.00".into(), &[points[0]; 2]), "£0.00\n▄▄");
}

#[test]
fn native_icons_are_square_with_alpha() {
    for bytes in [APP_ICON, TRAY_TEMPLATE, TRAY_COLOR] {
        let image = TrayIcon::from_png(bytes).unwrap();
        assert_eq!(image.width, image.height);
        assert_eq!(image.rgba.len(), (image.width * image.height * 4) as usize);
        assert!(image.rgba.as_chunks::<4>().0.iter().any(|p| p[3] == 0));
        assert!(image.rgba.as_chunks::<4>().0.iter().any(|p| p[3] == 255));
    }
}

#[test]
fn tray_events_reach_the_desk_and_halt_opens_only_a_review() {
    let size = (320., 160.);
    let app =
        rune::AppSpec::without_init("Ballast", size, |_, _| rune::el()).with_state(Desk::preview());
    let handle = app.handle();
    let mut rt = app.headless_runtime(size, rune::Env::default());
    let select = |id: &str| dispatch(&handle, TrayEvent::Menu(id.into()));

    let was_private = rt.state.prefs.privacy;
    select("privacy");
    select("activity");
    rt.frame(0.);
    assert_ne!(rt.state.prefs.privacy, was_private);
    assert_eq!(rt.state.page, crate::Page::Activity);
    select("halt");
    rt.frame(0.1);
    assert!(rt.state.pending.is_none(), "the demo is read-only");

    rt.state.forced_demo = false;
    rt.state.prefs.source = crate::Source::Managed;
    select("halt");
    rt.frame(0.2);
    let pending = rt.state.pending.as_ref().unwrap();
    assert_eq!(pending.action, crate::Change::Halt);
    assert!(pending.reason.text.is_empty());
    assert!(rt.take_shell_request().is_none());
    select("quit");
    rt.frame(0.3);
    assert_eq!(rt.take_shell_request(), Some(rune::Shell::Quit));
}
