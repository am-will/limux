use super::*;

fn pump_until(timeout: std::time::Duration, mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + timeout;
    while !done() && std::time::Instant::now() < deadline {
        while glib::MainContext::default().pending() {
            glib::MainContext::default().iteration(false);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

fn tab_ids(pane: &gtk::Widget) -> Vec<String> {
    pane::snapshot_pane_state(pane)
        .map(|state| state.tabs.into_iter().map(|tab| tab.id).collect())
        .unwrap_or_default()
}

// Issue #201: every new workspace's first tab used to be `terminal-0`, so dropping
// one workspace's first tab onto another left two tabs with the same id in one pane.
#[test]
#[ignore = "requires a graphical display and Ghostty resources"]
fn moving_a_first_tab_to_another_workspace_keeps_tab_ids_unique() {
    let temp = tempfile::tempdir().unwrap();
    for key in ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME"] {
        let path = temp.path().join(key);
        std::fs::create_dir_all(&path).unwrap();
        std::env::set_var(key, path);
    }

    crate::prepare_ghostty_runtime();
    adw::init().unwrap();
    crate::terminal::init_ghostty();
    let app = adw::Application::builder()
        .application_id("dev.limux.TabMoveTest")
        .build();
    app.register(None::<&gio::Cancellable>).unwrap();
    build_window(&app);
    let state = CONTROL_STATE.with(|slot| slot.borrow().as_ref().unwrap().clone());
    add_workspace_from_state(
        &state,
        &WorkspaceState {
            id: None,
            name: "target".to_string(),
            favorite: false,
            cwd: None,
            folder_path: None,
            autostart_command: None,
            color: None,
            group_id: None,
            layout: LayoutNodeState::Pane(PaneState::fallback(None)),
        },
    );
    pump_until(std::time::Duration::from_millis(300), || false);

    let (source, target_workspace_id, target) = {
        let s = state.borrow();
        assert_eq!(
            s.workspaces.len(),
            2,
            "expected the initial and the added workspace"
        );
        let source = &s.workspaces[0];
        let target = &s.workspaces[1];
        (
            find_leaf_pane(&source.root, gtk::Orientation::Horizontal, true),
            target.id.clone(),
            find_leaf_pane(&target.root, gtk::Orientation::Horizontal, true),
        )
    };
    let source_state = pane::snapshot_pane_state(&source).unwrap();
    let moved_tab_id = source_state.tabs[0].id.clone();
    let target_tab_id = tab_ids(&target)[0].clone();

    let payload = format!("{}:{moved_tab_id}", source_state.pane_id.unwrap());
    assert!(handle_tab_drop_to_workspace(
        &state,
        &target_workspace_id,
        &payload
    ));
    pump_until(std::time::Duration::from_secs(2), || {
        tab_ids(&target).len() >= 2
    });

    let ids = tab_ids(&target);
    assert_eq!(
        ids.len(),
        2,
        "moved tab did not land in the target pane: {ids:?}"
    );
    assert!(
        ids.contains(&moved_tab_id) && ids.contains(&target_tab_id),
        "target pane lost a tab id: {ids:?}"
    );
    assert_ne!(ids[0], ids[1], "duplicate tab ids in one pane: {ids:?}");

    let window = state.borrow().window.clone();
    window.close();
}

// Issue #221: a shell keeps the LIMUX_WORKSPACE_ID and LIMUX_SURFACE_ID it started
// with. The CLI sends a named surface unscoped, so after its tab moves to another
// workspace, even one whose old workspace is gone, the surface is found there; a
// request scoped to a workspace explicitly still stays in it.
#[test]
#[ignore = "requires a graphical display and Ghostty resources"]
fn a_tab_moved_to_another_workspace_answers_to_its_original_ids() {
    let temp = tempfile::tempdir().unwrap();
    for key in ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME"] {
        let path = temp.path().join(key);
        std::fs::create_dir_all(&path).unwrap();
        std::env::set_var(key, path);
    }

    crate::prepare_ghostty_runtime();
    adw::init().unwrap();
    crate::terminal::init_ghostty();
    let app = adw::Application::builder()
        .application_id("dev.limux.TabMoveWorkspaceIdsTest")
        .build();
    app.register(None::<&gio::Cancellable>).unwrap();
    build_window(&app);
    let state = CONTROL_STATE.with(|slot| slot.borrow().as_ref().unwrap().clone());
    for name in ["target", "other"] {
        add_workspace_from_state(
            &state,
            &WorkspaceState {
                id: None,
                name: name.to_string(),
                favorite: false,
                cwd: None,
                folder_path: None,
                autostart_command: None,
                color: None,
                group_id: None,
                layout: LayoutNodeState::Pane(PaneState::fallback(None)),
            },
        );
    }
    pump_until(std::time::Duration::from_millis(300), || false);

    let (source_workspace_id, source, target_workspace_id, target) = {
        let s = state.borrow();
        assert_eq!(s.workspaces.len(), 3);
        let source = &s.workspaces[0];
        let target = &s.workspaces[1];
        (
            source.id.clone(),
            find_leaf_pane(&source.root, gtk::Orientation::Horizontal, true),
            target.id.clone(),
            find_leaf_pane(&target.root, gtk::Orientation::Horizontal, true),
        )
    };
    let source_state = pane::snapshot_pane_state(&source).unwrap();
    let moved_tab_id = source_state.tabs[0].id.clone();
    // What the moved terminal's shell holds as LIMUX_SURFACE_ID.
    let surface_id = format!("{}:{moved_tab_id}", source_state.pane_id.unwrap());

    assert!(handle_tab_drop_to_workspace(
        &state,
        &target_workspace_id,
        &surface_id
    ));
    pump_until(std::time::Duration::from_secs(2), || {
        tab_ids(&target).contains(&moved_tab_id)
    });
    assert!(
        tab_ids(&target).contains(&moved_tab_id),
        "the tab never moved"
    );

    let index_of = |id: &str| {
        state
            .borrow()
            .workspaces
            .iter()
            .position(|workspace| workspace.id == id)
    };
    let target_index = index_of(&target_workspace_id).unwrap();
    let other_id = state.borrow().workspaces.last().unwrap().id.clone();
    assert_eq!(
        index_of(&source_workspace_id),
        None,
        "moving its only tab closes it"
    );

    let (index, surface) =
        control_request_target(&state, &WorkspaceTarget::Active, Some(&surface_id), false).unwrap();
    assert_eq!(index, target_index);
    let (_, _, tab_id) = control_surface_target(&state, index, surface.clone()).unwrap();
    assert_eq!(tab_id, moved_tab_id);
    assert!(control_terminal_target(&state, index, surface).is_some());

    // An explicit workspace scopes the request, even to a miss.
    for (workspace, expected) in [
        (
            source_workspace_id.as_str(),
            Err(SurfaceTargetError::WorkspaceNotFound),
        ),
        (other_id.as_str(), Err(SurfaceTargetError::SurfaceNotFound)),
        (target_workspace_id.as_str(), Ok(target_index)),
    ] {
        let index = control_request_target(
            &state,
            &WorkspaceTarget::Handle(workspace.to_string()),
            Some(&surface_id),
            false,
        )
        .map(|(index, _)| index);
        assert_eq!(index, expected, "scoped to {workspace}");
    }

    let window = state.borrow().window.clone();
    window.close();
}

// A hint is resolved once, over the tabs the request can act on: a weaker match
// elsewhere never wins a tie, and a tab the request cannot act on never steers it
// to a workspace without a match.
#[test]
#[ignore = "requires a graphical display and Ghostty resources"]
fn an_unscoped_surface_hint_is_resolved_once_across_workspaces() {
    use crate::layout_state::{TabContentState, TabState};

    let temp = tempfile::tempdir().unwrap();
    for key in ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME"] {
        let path = temp.path().join(key);
        std::fs::create_dir_all(&path).unwrap();
        std::env::set_var(key, path);
    }

    crate::prepare_ghostty_runtime();
    adw::init().unwrap();
    crate::terminal::init_ghostty();
    let app = adw::Application::builder()
        .application_id("dev.limux.SurfaceHintAcrossWorkspacesTest")
        .build();
    app.register(None::<&gio::Cancellable>).unwrap();
    build_window(&app);
    let state = CONTROL_STATE.with(|slot| slot.borrow().as_ref().unwrap().clone());

    let keybinds = |id: &str| TabState {
        id: id.to_string(),
        custom_name: None,
        pinned: false,
        content: TabContentState::Keybinds {},
    };
    // `x` is a moved terminal; `0:x` and `5:x` are restored tab ids, so the hints
    // `0:x` and `5:x` also name `x` through a stale pane.
    let layouts = [
        ("moved", TabState::terminal("x", None)),
        ("keybinds", keybinds("0:x")),
        ("left", TabState::terminal("5:x", None)),
        ("right", TabState::terminal("5:x", None)),
    ];
    for (name, tab) in layouts {
        add_workspace_from_state(
            &state,
            &WorkspaceState {
                id: None,
                name: name.to_string(),
                favorite: false,
                cwd: None,
                folder_path: None,
                autostart_command: None,
                color: None,
                group_id: None,
                layout: LayoutNodeState::Pane(PaneState {
                    pane_id: None,
                    active_tab_id: Some(tab.id.clone()),
                    tabs: vec![tab],
                }),
            },
        );
    }
    let moved_index = state
        .borrow()
        .workspaces
        .iter()
        .position(|workspace| workspace.name == "moved")
        .unwrap();
    select_workspace_by_index(&state, moved_index);
    pump_until(std::time::Duration::from_millis(300), || false);

    let terminal_target = |hint: &str| {
        let (index, surface) =
            control_request_target(&state, &WorkspaceTarget::Active, Some(hint), true).ok()?;
        let (payload, _) = control_terminal_target(&state, index, surface)?;
        Some((index, payload["surface_id"].as_str()?.to_string()))
    };

    // `5:x` names two terminals exactly: the stale alias `x` must not win.
    assert_eq!(terminal_target("5:x"), None);
    // Only `x` is a terminal named by `0:x`.
    let (index, surface_id) = terminal_target("0:x").expect("the moved terminal");
    assert_eq!(index, moved_index);
    assert!(surface_id.ends_with(":x"), "{surface_id}");

    let window = state.borrow().window.clone();
    window.close();
}

// Zooming a pane detaches its siblings from the workspace root. A surface in a
// detached pane is still found by its id, but health and pane.create, which
// read the root, must answer that it is not found rather than an empty list or
// a missing pane.
#[test]
#[ignore = "requires a graphical display and Ghostty resources"]
fn a_surface_hidden_by_a_zoom_is_reported_not_found() {
    use crate::layout_state::{SplitOrientation, SplitState, TabState};

    let temp = tempfile::tempdir().unwrap();
    for key in ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME"] {
        let path = temp.path().join(key);
        std::fs::create_dir_all(&path).unwrap();
        std::env::set_var(key, path);
    }

    crate::prepare_ghostty_runtime();
    adw::init().unwrap();
    crate::terminal::init_ghostty();
    let app = adw::Application::builder()
        .application_id("dev.limux.ZoomedSurfaceHealthTest")
        .build();
    app.register(None::<&gio::Cancellable>).unwrap();
    build_window(&app);
    let state = CONTROL_STATE.with(|slot| slot.borrow().as_ref().unwrap().clone());

    let pane = |id: &str| {
        Box::new(LayoutNodeState::Pane(PaneState {
            pane_id: None,
            active_tab_id: Some(id.to_string()),
            tabs: vec![TabState::terminal(id, None)],
        }))
    };
    add_workspace_from_state(
        &state,
        &WorkspaceState {
            id: None,
            name: "zoomed".to_string(),
            favorite: false,
            cwd: None,
            folder_path: None,
            autostart_command: None,
            color: None,
            group_id: None,
            layout: LayoutNodeState::Split(SplitState {
                orientation: SplitOrientation::Horizontal,
                ratio: 0.5,
                start: pane("left"),
                end: pane("right"),
            }),
        },
    );
    let index = state.borrow().workspaces.len() - 1;
    select_workspace_by_index(&state, index);
    pump_until(std::time::Duration::from_millis(300), || false);

    let (root, container) = {
        let s = state.borrow();
        let workspace = &s.workspaces[index];
        (workspace.root.clone(), workspace.split_container.clone())
    };
    let left = find_leaf_pane(&root, gtk::Orientation::Horizontal, true);
    let right = find_leaf_pane(&root, gtk::Orientation::Horizontal, false);
    assert!(container.toggle_zoom(&left));
    pump_until(std::time::Duration::from_millis(300), || false);
    assert!(
        pane_in_direction(&state, &left, Direction::Right).is_none(),
        "directional navigation must not target a sibling hidden by zoom"
    );

    let target = WorkspaceTarget::Index(index);
    let (_, surface) = control_request_target(&state, &target, Some("right"), false).unwrap();
    let health = {
        let s = state.borrow();
        surface_health_payload(&state, &s.workspaces[index], surface)
    };
    assert!(health.is_err(), "{health:?}");
    let created = resolve_pane_create_target(
        &state,
        &target,
        Some("right"),
        None,
        PaneCreateDirection::Right,
    )
    .err();
    assert_eq!(
        created,
        Some(PaneCreateTargetError::InvalidSurfaceId("right".to_string()))
    );

    // Revealing the hidden sibling unzooms in-place and makes it visible again.
    assert!(container.reveal_pane(&right));
    pump_until(std::time::Duration::from_millis(300), || false);
    assert!(split_tree::is_visible_within_root(&right, &root));
    assert!(pane_in_direction(&state, &left, Direction::Right).is_some());

    let window = state.borrow().window.clone();
    window.close();
}

#[test]
#[ignore = "requires a graphical display and Ghostty resources"]
fn a_workspace_name_that_several_workspaces_share_is_rejected_with_their_ids() {
    let temp = tempfile::tempdir().unwrap();
    for key in ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME"] {
        let path = temp.path().join(key);
        std::fs::create_dir_all(&path).unwrap();
        std::env::set_var(key, path);
    }

    crate::prepare_ghostty_runtime();
    adw::init().unwrap();
    crate::terminal::init_ghostty();
    let app = adw::Application::builder()
        .application_id("dev.limux.SharedWorkspaceNameTest")
        .build();
    app.register(None::<&gio::Cancellable>).unwrap();
    build_window(&app);
    let state = CONTROL_STATE.with(|slot| slot.borrow().as_ref().unwrap().clone());
    for name in ["api", "api", "2024"] {
        add_workspace_from_state(&state, &workspace_state_with_folder(name, "/"));
    }
    let ids: Vec<String> = {
        let s = state.borrow();
        s.workspaces.iter().map(|ws| ws.id.clone()).collect()
    };
    let list_panes = |target| {
        let (reply, rx) = std::sync::mpsc::channel();
        handle_control_command(&state, ControlCommand::ListPanes { target, reply });
        rx.try_recv().expect("pane.list replies at once")
    };
    let name = |name: &str| WorkspaceTarget::Name(name.to_string());

    assert_eq!(
        list_panes(name("api")),
        Err(BridgeError::invalid_params(format!(
            "several workspaces are named \"api\"; use the workspace id: {}, {}",
            ids[1], ids[2]
        )))
    );
    for target in [name("2024"), WorkspaceTarget::Handle(ids[1].clone())] {
        assert!(list_panes(target).is_ok());
    }

    let window = state.borrow().window.clone();
    window.close();
}

#[test]
#[ignore = "requires a graphical display and Ghostty resources"]
fn promoting_a_tab_creates_a_workspace_and_supports_target_groups() {
    let temp = tempfile::tempdir().unwrap();
    for key in ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME"] {
        let path = temp.path().join(key);
        std::fs::create_dir_all(&path).unwrap();
        std::env::set_var(key, path);
    }

    crate::prepare_ghostty_runtime();
    adw::init().unwrap();
    crate::terminal::init_ghostty();
    let app = adw::Application::builder()
        .application_id("dev.limux.TabPromoteWorkspaceTest")
        .build();
    app.register(None::<&gio::Cancellable>).unwrap();
    build_window(&app);
    let state = CONTROL_STATE.with(|slot| slot.borrow().as_ref().unwrap().clone());
    pump_until(std::time::Duration::from_millis(300), || false);

    let source_pane = {
        let s = state.borrow();
        assert_eq!(s.workspaces.len(), 1);
        find_leaf_pane(&s.workspaces[0].root, gtk::Orientation::Horizontal, true)
    };
    let sole_tab_id = tab_ids(&source_pane)[0].clone();
    assert!(
        !can_promote_tab_to_workspace(&state, &source_pane, &sole_tab_id),
        "sole tab in a single-pane workspace should not be promotable"
    );
    assert!(!promote_tab_to_workspace(
        &state,
        &source_pane,
        &sole_tab_id,
        None
    ));
    assert_eq!(state.borrow().workspaces.len(), 1);

    // Adding a second tab makes promotion available and keeps the original workspace intact.
    pane::add_terminal_tab_to_pane(&source_pane);
    let second_tab_id = pane::active_surface_summary(&source_pane).unwrap().tab_id;
    assert_ne!(second_tab_id, sole_tab_id);
    assert!(can_promote_tab_to_workspace(
        &state,
        &source_pane,
        &second_tab_id
    ));
    assert!(promote_tab_to_workspace(
        &state,
        &source_pane,
        &second_tab_id,
        None
    ));
    let promoted_pane = {
        let s = state.borrow();
        assert_eq!(s.workspaces.len(), 2);
        let active = s.active_workspace().unwrap();
        find_leaf_pane(&active.root, gtk::Orientation::Horizontal, true)
    };
    pump_until(std::time::Duration::from_secs(2), || {
        pane::tab_content_attached(&promoted_pane, &second_tab_id)
    });
    assert!(
        pane::tab_content_attached(&promoted_pane, &second_tab_id),
        "promoted tab content did not attach after repaint"
    );
    assert_eq!(tab_ids(&source_pane), vec![sole_tab_id.clone()]);
    assert_eq!(tab_ids(&promoted_pane), vec![second_tab_id.clone()]);

    // Dropping a tab onto a workspace group header promotes it directly into that group.
    let group_id = sidebar_groups::create_group(&state, Some("Backend"), None, &[]).unwrap();
    pane::add_terminal_tab_to_pane(&source_pane);
    let third = pane::active_surface_summary(&source_pane).unwrap();
    let payload = format!("{}:{}", third.pane_id, third.tab_id);
    assert!(create_workspace_for_tab_in_group(
        &state,
        &payload,
        Some(&group_id)
    ));
    let (grouped_ws_id, grouped_pane) = {
        let s = state.borrow();
        assert_eq!(s.workspaces.len(), 3);
        let active = s.active_workspace().unwrap();
        (
            active.id.clone(),
            find_leaf_pane(&active.root, gtk::Orientation::Horizontal, true),
        )
    };
    pump_until(std::time::Duration::from_secs(2), || {
        pane::tab_content_attached(&grouped_pane, &third.tab_id)
    });
    assert!(
        pane::tab_content_attached(&grouped_pane, &third.tab_id),
        "grouped tab content did not attach after repaint"
    );
    assert_eq!(tab_ids(&grouped_pane), vec![third.tab_id]);
    assert!(
        state
            .borrow()
            .sidebar
            .group(&group_id)
            .unwrap()
            .members()
            .contains(&grouped_ws_id),
        "promoted workspace should be placed inside the target group"
    );

    // A single tab inside a split pane is promotable and collapses its source pane cleanly.
    select_workspace_by_index(&state, 0);
    let source_ws_id = state.borrow().workspaces[0].id.clone();
    split_pane(
        &state,
        &source_ws_id,
        &source_pane,
        gtk::Orientation::Horizontal,
        SplitPaneOptions {
            initial_state: None,
            skip_default_tab: false,
            inherit_active_directory: false,
            new_pane_first: false,
            persist: false,
            suppress_initial_autostart: true,
        },
    );
    pump_until(std::time::Duration::from_millis(300), || false);
    assert!(!state.borrow().workspaces[0]
        .split_container
        .is_single_pane());
    let right_pane = {
        let s = state.borrow();
        find_leaf_pane(&s.workspaces[0].root, gtk::Orientation::Horizontal, false)
    };
    let split_tab_id = tab_ids(&right_pane)[0].clone();
    assert!(can_promote_tab_to_workspace(
        &state,
        &right_pane,
        &split_tab_id
    ));
    assert!(promote_tab_to_workspace(
        &state,
        &right_pane,
        &split_tab_id,
        None
    ));
    let split_promoted_pane = {
        let s = state.borrow();
        assert_eq!(s.workspaces.len(), 4);
        let active = s.active_workspace().unwrap();
        find_leaf_pane(&active.root, gtk::Orientation::Horizontal, true)
    };
    pump_until(std::time::Duration::from_secs(2), || {
        pane::tab_content_attached(&split_promoted_pane, &split_tab_id)
            && right_pane.parent().is_none()
    });
    assert!(
        pane::tab_content_attached(&split_promoted_pane, &split_tab_id),
        "split-pane promoted tab content did not attach after repaint"
    );
    assert!(
        right_pane.parent().is_none(),
        "empty source split pane did not detach after repaint"
    );
    assert!(state.borrow().workspaces[0]
        .split_container
        .is_single_pane());
    assert!(
        !can_promote_tab_to_workspace(&state, &right_pane, &split_tab_id),
        "retired pane must not be considered promotable"
    );

    let window = state.borrow().window.clone();
    window.close();
    pump_until(std::time::Duration::from_millis(200), || false);
}
