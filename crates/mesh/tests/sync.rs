//! Two apps, one session: what one publishes the other hears — and a device
//! that opens the session later hears its whole state on the way in.

use std::net::SocketAddr;
use std::time::Duration;

use shroom_backend::transcript::{self, Record};
use shroom_mesh::{Heard, Link, Mesh, key};

fn free_addr() -> SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap()
}

fn temp(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("shroom-mesh-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn prompt(text: &str) -> Record {
    Record::UserMessage {
        author: "u".into(),
        device: "d".into(),
        text: text.into(),
        images: Vec::new(),
    }
}

/// The next thing `link` hears that this predicate wants.
async fn hear(link: &Link, mut wanted: impl FnMut(&Heard) -> bool) -> Heard {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        while let Some(heard) = link.poll() {
            if wanted(&heard) {
                return heard;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "nothing heard in time"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn two_apps_share_a_session_and_a_late_one_catches_up() {
    let dir = temp("sync");
    let addr = free_addr();
    let (node, here) = Mesh::serve(addr, &dir).await.unwrap();
    let there = Mesh::connect(addr).await.unwrap();
    let a = Link::start(here.clone(), Vec::new());
    let b = Link::start(there.clone(), Vec::new());
    let session = key("dev-a", 1);

    // a shares it: b hears about it, then about everything it does.
    a.share(&session, "a session", "/project");
    let announced = hear(&b, |heard| matches!(heard, Heard::Session { .. })).await;
    assert!(matches!(
        announced,
        Heard::Session { ref key, ref title, .. } if key == &session && title == "a session"
    ));

    // b has nothing yet, so its first news is an empty transcript; the text
    // it was written with follows.
    a.body(&session, "hello");
    let body = hear(
        &b,
        |heard| matches!(heard, Heard::Body { text, .. } if text == "hello"),
    )
    .await;
    assert!(matches!(body, Heard::Body { ref text, .. } if text == "hello"));

    // An append is one op on the wire and the whole text across this seam.
    a.body(&session, "hello, world");
    let body = hear(
        &b,
        |heard| matches!(heard, Heard::Body { text, .. } if text == "hello, world"),
    )
    .await;
    assert!(matches!(body, Heard::Body { ref text, .. } if text == "hello, world"));

    // And the other way: what b writes, a hears.
    b.body(&session, "hello, world!");
    let body = hear(
        &a,
        |heard| matches!(heard, Heard::Body { text, .. } if text == "hello, world!"),
    )
    .await;
    assert!(matches!(body, Heard::Body { ref text, .. } if text == "hello, world!"));

    // The conversation follows the same way.
    let first = prompt("what is here?");
    a.log(&session, std::slice::from_ref(&first));
    let log = hear(&b, |heard| matches!(heard, Heard::Log { records, .. } if records == std::slice::from_ref(&first))).await;
    let Heard::Log { records, .. } = log else {
        unreachable!()
    };
    assert_eq!(records, vec![first.clone()]);

    let second = prompt("and there?");
    a.log(&session, &[first.clone(), second.clone()]);
    let both = [first.clone(), second.clone()];
    let log = hear(
        &b,
        |heard| matches!(heard, Heard::Log { records, .. } if *records == both),
    )
    .await;
    let Heard::Log { records, .. } = log else {
        unreachable!()
    };
    assert_eq!(records, vec![first.clone(), second.clone()]);

    // A rewind says what replaced what: the stream keeps what happened, and
    // what a reader hears is the folded conversation.
    a.log(&session, std::slice::from_ref(&first));
    let log = hear(&b, |heard| {
        matches!(heard, Heard::Log { records, .. }
            if *records == std::slice::from_ref(&first))
    })
    .await;
    let Heard::Log { records, .. } = log else {
        unreachable!()
    };
    assert_eq!(records, vec![first.clone()]);
    let raw = here.read(&session).await.unwrap();
    assert_eq!(raw.len(), 3);
    assert!(matches!(raw[2], Record::Rewrite { .. }));

    // A device that opens the session now hears it whole, from zero. View
    // and log are separate streams, so they may arrive in either order.
    let late = Link::start(there.clone(), vec![session.clone()]);
    let mut body = None;
    let mut log = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while body.is_none() || log.is_none() {
        while let Some(heard) = late.poll() {
            match heard {
                Heard::Body { text, .. } if text == "hello, world!" => body = Some(text),
                Heard::Log { records, .. } => log = Some(records),
                _ => {}
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the late device never caught up"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(body.as_deref(), Some("hello, world!"));
    let records = log.unwrap();
    assert_eq!(
        transcript::messages(&records),
        transcript::messages(std::slice::from_ref(&first))
    );

    node.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// A device never hears its own words back: publishing twice before the
/// stream caught up used to come back as a body that undid the later one.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_never_hears_its_own_ops_back() {
    let dir = temp("echo");
    let addr = free_addr();
    let (node, mesh) = Mesh::serve(addr, &dir).await.unwrap();
    let a = Link::start(mesh.clone(), Vec::new());
    let session = key("dev-a", 7);
    a.share(&session, "echo", "/project");
    a.body(&session, "one");
    a.body(&session, "one two");
    // Give the stream every chance to send it back.
    tokio::time::sleep(Duration::from_millis(500)).await;
    while let Some(heard) = a.poll() {
        assert!(
            !matches!(heard, Heard::Body { .. }),
            "its own body came back: {heard:?}"
        );
    }
    // And the stream has both appends, in order: anyone opening it reads
    // exactly what this device wrote.
    let reader = Link::start(mesh, vec![session.clone()]);
    let body = hear(
        &reader,
        |heard| matches!(heard, Heard::Body { text, .. } if text == "one two"),
    )
    .await;
    assert!(matches!(body, Heard::Body { ref text, .. } if text == "one two"));
    node.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Wait until the mesh log satisfies `check`, returning it.
async fn wait_log(mesh: &Mesh, key: &str, mut check: impl FnMut(&[Record]) -> bool) -> Vec<Record> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(records) = mesh.read(key).await
            && check(&records)
        {
            return records;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the log never reached the expected state"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A rewrite keeps the stream at one rewrite, not one more on every save
/// after it; a later append is still a single appended record.
#[tokio::test(flavor = "multi_thread")]
async fn a_rewrite_is_not_repeated_by_every_later_save() {
    let dir = temp("rewrite-once");
    let addr = free_addr();
    let (node, mesh) = Mesh::serve(addr, &dir).await.unwrap();
    let session = key("dev-a", 11);
    let a = Link::start(mesh.clone(), vec![session.clone()]);
    let first = prompt("first");
    let second = prompt("second");
    let third = prompt("third");

    a.log(&session, std::slice::from_ref(&first));
    wait_log(&mesh, &session, |records| records.len() == 1).await;
    a.log(&session, &[first.clone(), second.clone()]);
    wait_log(&mesh, &session, |records| records.len() == 2).await;
    a.log(&session, std::slice::from_ref(&first));
    let after_rewind = wait_log(&mesh, &session, |records| records.len() == 3).await;
    assert!(matches!(after_rewind[2], Record::Rewrite { .. }));

    // Saving the same conversation again must append nothing.
    a.log(&session, std::slice::from_ref(&first));
    a.log(&session, std::slice::from_ref(&first));
    tokio::time::sleep(Duration::from_millis(400)).await;
    let unchanged = mesh.read(&session).await.unwrap();
    assert_eq!(
        unchanged.len(),
        3,
        "a repeated save appended: {unchanged:?}"
    );

    // Extending the conversation appends only the new record, even though
    // the stream still holds the older rewrite.
    a.log(&session, &[first.clone(), third.clone()]);
    let records = wait_log(&mesh, &session, |records| records.len() == 4).await;
    assert!(
        matches!(records.last(), Some(Record::UserMessage { text, .. }) if text == "third"),
        "the append was not a plain record: {records:?}"
    );
    assert_eq!(
        transcript::messages(&records),
        transcript::messages(&[first, third])
    );
    node.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// A device does not hear its own log entries replayed, but does hear the
/// other device's.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_never_hears_its_own_log_back() {
    let dir = temp("log-echo");
    let addr = free_addr();
    let (node, here) = Mesh::serve(addr, &dir).await.unwrap();
    let there = Mesh::connect(addr).await.unwrap();
    let session = key("dev-a", 12);
    let a = Link::start(here, vec![session.clone()]);
    let b = Link::start(there, vec![session.clone()]);
    let first = prompt("one");
    let second = prompt("two");

    a.log(&session, std::slice::from_ref(&first));
    let heard = hear(
        &b,
        |heard| matches!(heard, Heard::Log { records, .. } if records == std::slice::from_ref(&first)),
    )
    .await;
    assert!(matches!(heard, Heard::Log { .. }));

    tokio::time::sleep(Duration::from_millis(300)).await;
    while let Some(heard) = a.poll() {
        assert!(
            !matches!(heard, Heard::Log { .. }),
            "its own log came back: {heard:?}"
        );
    }

    // The other device's append does reach a.
    b.log(&session, &[first.clone(), second.clone()]);
    let heard = hear(
        &a,
        |heard| matches!(heard, Heard::Log { records, .. }
            if transcript::messages(records) == transcript::messages(&[first.clone(), second.clone()])),
    )
    .await;
    assert!(matches!(heard, Heard::Log { .. }));

    // And b's own save is not echoed either.
    tokio::time::sleep(Duration::from_millis(300)).await;
    while let Some(heard) = b.poll() {
        assert!(
            !matches!(heard, Heard::Log { .. }),
            "b's own log came back: {heard:?}"
        );
    }
    node.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn two_startup_copies_do_not_duplicate_or_roll_back() {
    let dir = temp("seed");
    let addr = free_addr();
    let (node, here) = Mesh::serve(addr, &dir).await.unwrap();
    let there = Mesh::connect(addr).await.unwrap();
    let session = key("dev-a", 7);
    let a = Link::start(here.clone(), vec![session.clone()]);
    let b = Link::start(there.clone(), vec![session.clone()]);
    let first = prompt("one");
    let records = vec![first.clone()];

    // Both apps open the same session and publish the same startup copies.
    a.seed_body(&session, "hello");
    a.seed_log(&session, &records);
    b.seed_body(&session, "hello");
    b.seed_log(&session, &records);
    // One app moves on immediately.
    a.body(&session, "hello, world");
    a.log(&session, &[first.clone(), prompt("two")]);

    // A late reader sees the transcript once, not twice, and the new text
    // and turn are still there.
    let c = Link::start(there.clone(), vec![session.clone()]);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut body = None;
    let mut log = None;
    while (body.is_none() || log.is_none()) && tokio::time::Instant::now() < deadline {
        while let Some(heard) = c.poll() {
            match heard {
                Heard::Body { text, .. } if text == "hello, world" => body = Some(text),
                Heard::Log { records, .. } if transcript::messages(&records).len() == 2 => {
                    log = Some(records);
                }
                _ => {}
            }
        }
        if body.is_none() || log.is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    assert_eq!(body.as_deref(), Some("hello, world"));
    let records = log.expect("no two-message log heard");
    let messages = transcript::messages(&records);
    assert_eq!(messages.len(), 2, "{records:?}");
    assert_eq!(
        messages[0],
        transcript::messages(&[first])[0],
        "{records:?}"
    );
    assert_eq!(
        messages[1],
        transcript::messages(&[prompt("two")])[0],
        "{records:?}"
    );

    node.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// The live tail is ephemeral: thinking and running tool calls reach the
/// other app while the run is still going, and an empty update clears them.
#[tokio::test(flavor = "multi_thread")]
async fn live_state_reaches_the_other_app_and_clears() {
    let dir = temp("live");
    let addr = free_addr();
    let (node, here) = Mesh::serve(addr, &dir).await.unwrap();
    let there = Mesh::connect(addr).await.unwrap();
    let session = key("dev-a", 21);
    let a = Link::start(here, vec![session.clone()]);
    let b = Link::start(there, vec![session.clone()]);

    let want = "thinking about the code\n";
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut heard = false;
    while !heard && tokio::time::Instant::now() < deadline {
        a.live(&session, want);
        while let Some(event) = b.poll() {
            if matches!(event, Heard::Live { ref key, ref text } if key == &session && text == want)
            {
                heard = true;
            }
        }
        if !heard {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    assert!(heard, "live tail never reached the other app");

    // The publishing app does not hear its own live tail back.
    while let Some(heard) = a.poll() {
        assert!(
            !matches!(heard, Heard::Live { .. }),
            "publisher heard its own live tail: {heard:?}"
        );
    }

    a.live(&session, "");
    let cleared = hear(
        &b,
        |heard| matches!(heard, Heard::Live { key, text } if key == &session && text.is_empty()),
    )
    .await;
    assert!(matches!(cleared, Heard::Live { ref text, .. } if text.is_empty()));

    node.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Replaying a log with many full-history rewrites folds them in place and
/// delivers only the final folded conversation once replay finishes.
#[tokio::test(flavor = "multi_thread")]
async fn replay_folds_many_rewrites_without_accumulating_them() {
    let dir = temp("rewrite-replay");
    let addr = free_addr();
    let (node, mesh) = Mesh::serve(addr, &dir).await.unwrap();
    let session = key("dev-a", 99);
    let pad = "x".repeat(16 * 1024);
    for i in 0..40 {
        let rewrite = Record::Rewrite {
            records: vec![prompt(&format!("turn-{i}-{pad}"))],
        };
        mesh.append(&session, &[rewrite]).await.unwrap();
    }

    let reader = Link::start(mesh.clone(), vec![session.clone()]);
    let heard = hear(&reader, |heard| matches!(heard, Heard::Log { .. })).await;
    let Heard::Log { records, .. } = heard else {
        unreachable!()
    };
    assert_eq!(records.len(), 1, "rewrites folded down to latest state");
    assert_eq!(
        records[0],
        prompt(&format!("turn-39-{pad}")),
        "latest rewrite won"
    );

    // No earlier intermediate replay snapshots should arrive behind it.
    tokio::time::sleep(Duration::from_millis(200)).await;
    while let Some(extra) = reader.poll() {
        assert!(
            !matches!(extra, Heard::Log { .. }),
            "unexpected extra replay log: {extra:?}"
        );
    }

    node.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// A device opening a project with `start_shared` does not replay its own
/// sessions from other projects that were announced on the mesh.
#[tokio::test(flavor = "multi_thread")]
async fn shared_link_skips_own_sessions_from_other_projects() {
    let dir = temp("skip-other-project");
    let local_dir = temp("skip-other-project-local");
    let addr = free_addr();
    let (node, mesh) = Mesh::serve(addr, &dir).await.unwrap();
    let local = shroom_mesh::Local::open(&local_dir).unwrap();
    let app = local.app();
    let device = app.device().to_string();

    let mine_here = key(&device, 1);
    let mine_elsewhere = key(&device, 2);
    let remote = key("other-device", 3);

    let seeder = Link::start(mesh.clone(), Vec::new());
    seeder.share(&mine_here, "here", "/proj-a");
    seeder.body(&mine_here, "local project text");
    seeder.share(&mine_elsewhere, "elsewhere", "/proj-b");
    seeder.body(&mine_elsewhere, "other project text");
    seeder.share(&remote, "from phone", "/proj-c");
    seeder.body(&remote, "remote device text");
    tokio::time::sleep(Duration::from_millis(400)).await;

    let reader = Link::start_shared(mesh.clone(), vec![mine_here.clone()], app);
    let mut saw_here = false;
    let mut saw_remote = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while (!saw_here || !saw_remote) && tokio::time::Instant::now() < deadline {
        while let Some(heard) = reader.poll() {
            match heard {
                Heard::Body { key, text } if key == mine_here && text == "local project text" => {
                    saw_here = true;
                }
                Heard::Body { key, text } if key == remote && text == "remote device text" => {
                    saw_remote = true;
                }
                Heard::Body { key, .. } | Heard::Log { key, .. } if key == mine_elsewhere => {
                    panic!("followed own session from another project: {key}");
                }
                _ => {}
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(saw_here, "never heard tracked local session");
    assert!(saw_remote, "never heard remote device session");

    tokio::time::sleep(Duration::from_millis(300)).await;
    while let Some(heard) = reader.poll() {
        assert!(
            !matches!(heard, Heard::Body { ref key, .. } | Heard::Log { ref key, .. } if key == &mine_elsewhere),
            "followed own session from another project: {heard:?}"
        );
    }

    node.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&local_dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_prompt_and_abort_reach_owner_without_echoing_sender() {
    let dir = temp("remote-cmd");
    let addr = free_addr();
    let (node, here) = Mesh::serve(addr, &dir).await.unwrap();
    let there = Mesh::connect(addr).await.unwrap();
    let session = key("pc-dev", 1);

    let owner = Link::start(here, vec![session.clone()]);
    let phone = Link::start(there, vec![session.clone()]);
    // Wait until both links are connected and following the cmd stream.
    let _ = hear(&owner, |h| {
        matches!(
            h,
            Heard::Status {
                connected: true,
                ..
            }
        )
    })
    .await;
    let _ = hear(&phone, |h| {
        matches!(
            h,
            Heard::Status {
                connected: true,
                ..
            }
        )
    })
    .await;
    tokio::time::sleep(Duration::from_millis(250)).await;

    phone.prompt(
        &session,
        "msg-42",
        "fix the build",
        Some("anthropic/claude-sonnet-4-5".into()),
        Some("high".into()),
    );
    let heard = hear(
        &owner,
        |h| matches!(h, Heard::Prompt { id, text, .. } if id == "msg-42" && text == "fix the build"),
    )
    .await;
    assert!(matches!(
        heard,
        Heard::Prompt {
            ref model,
            ref effort,
            ..
        } if model.as_deref() == Some("anthropic/claude-sonnet-4-5")
            && effort.as_deref() == Some("high")
    ));

    phone.abort(&session);
    let aborted = hear(
        &owner,
        |h| matches!(h, Heard::Abort { key } if key == &session),
    )
    .await;
    assert!(matches!(aborted, Heard::Abort { .. }));

    // Sender must never hear its own commands back.
    tokio::time::sleep(Duration::from_millis(250)).await;
    while let Some(h) = phone.poll() {
        assert!(
            !matches!(h, Heard::Prompt { .. } | Heard::Abort { .. }),
            "sender heard its own command back: {h:?}"
        );
    }

    node.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn on_demand_syncs_metadata_in_real_time_and_follows_selected_session_only() {
    let dir = temp("on-demand");
    let addr = free_addr();
    let (node, here) = Mesh::serve(addr, &dir).await.unwrap();

    let s1 = key("pc-dev", 1);
    let s2 = key("pc-dev", 2);
    let app_a_local = shroom_mesh::Local::open(dir.join("local-a")).unwrap();
    let app_a = app_a_local.app();
    app_a.set("settings", r#"{"model":"pc/fast"}"#);
    app_a.set("available_models", r#"[{"id":"pc/fast"}]"#);
    // Heavy / PC-only keys must not flood on-demand mobile clients.
    app_a.set("models", r#"{"huge":"blob"}"#);
    app_a.set("ext/demo.wasm", "AQID");
    app_a.set("agent/1/a1", "{}");

    let a = Link::start_shared(here, vec![s1.clone(), s2.clone()], app_a);
    a.publish_state("settings");
    a.publish_state("available_models");
    a.publish_state("models");
    a.publish_state("ext/demo.wasm");
    a.publish_state("agent/1/a1");

    a.share(&s1, "old idle chat", "/repo-old");
    a.body(&s1, "old body\n");
    a.meta(
        &s1,
        shroom_mesh::SessionMeta {
            title: "old idle chat".into(),
            project: "/repo-old".into(),
            updated_ms: 1_000,
            running: false,
            model: None,
        },
    );

    a.share(&s2, "active pc chat", "/repo-new");
    a.body(&s2, "active body\n");
    a.log(&s2, &[prompt("working")]);
    a.meta(
        &s2,
        shroom_mesh::SessionMeta {
            title: "active pc chat".into(),
            project: "/repo-new".into(),
            updated_ms: 2_000,
            running: true,
            model: Some("pc/fast".into()),
        },
    );
    a.live(&s2, "✻ thinking live\n");

    let app_b_local = shroom_mesh::Local::open(dir.join("local-b")).unwrap();
    let app_b = app_b_local.app();
    let b = Link::open_on_demand(shroom_mesh::Where::Join(addr), app_b.clone());

    // Metadata for both sessions arrives immediately without any Body/Log replay.
    let mut got_s1 = false;
    let mut got_s2 = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while !(got_s1 && got_s2) {
        while let Some(ev) = b.poll() {
            match ev {
                Heard::Meta { key, meta } if key == s1 && meta.title == "old idle chat" => {
                    got_s1 = true;
                }
                Heard::Meta { key, meta }
                    if key == s2 && meta.running && meta.updated_ms == 2_000 =>
                {
                    got_s2 = true;
                }
                Heard::Body { key, .. } | Heard::Log { key, .. } => {
                    panic!("on-demand client eagerly replayed unwatched session {key}");
                }
                _ => {}
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "metadata did not arrive in time"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert_eq!(
        app_b.get("available_models").as_deref(),
        Some(r#"[{"id":"pc/fast"}]"#)
    );
    assert_eq!(app_b.get("models"), None, "heavy catalog skipped on mobile");
    assert_eq!(
        app_b.get("ext/demo.wasm"),
        None,
        "wasm binaries skipped on mobile"
    );
    assert_eq!(
        app_b.get("agent/1/a1"),
        None,
        "subagent blobs skipped on mobile"
    );

    // Selecting s2 watches ONLY s2 and delivers its body, log, and live tail.
    b.watch_session(&s2);
    let mut got_body = false;
    let mut got_log = false;
    let mut got_live = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while !(got_body && got_log && got_live) {
        while let Some(ev) = b.poll() {
            match ev {
                Heard::Body { key, text } if key == s2 && text == "active body\n" => {
                    got_body = true;
                }
                Heard::Log { key, records } if key == s2 && !records.is_empty() => {
                    got_log = true;
                }
                Heard::Live { key, text } if key == s2 && text.contains("thinking live") => {
                    got_live = true;
                }
                Heard::Body { key, .. } | Heard::Log { key, .. } if key == s1 => {
                    panic!("unwatched session {s1} leaked into b");
                }
                _ => {}
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "watched session did not deliver body={got_body} log={got_log} live={got_live}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Unwatching s2 stops live updates while metadata updates still arrive.
    b.unwatch_session(&s2);
    tokio::time::sleep(Duration::from_millis(100)).await;
    while b.poll().is_some() {}
    a.live(&s2, "should not arrive after unwatch");
    a.meta(
        &s2,
        shroom_mesh::SessionMeta {
            title: "active pc chat".into(),
            project: "/repo-new".into(),
            updated_ms: 3_000,
            running: false,
            model: Some("pc/fast".into()),
        },
    );
    let meta = hear(&b, |ev| {
        matches!(ev, Heard::Meta { key, meta } if key == &s2 && !meta.running && meta.updated_ms == 3_000)
    })
    .await;
    assert!(matches!(meta, Heard::Meta { .. }));
    while let Some(ev) = b.poll() {
        assert!(
            !matches!(ev, Heard::Live { .. }),
            "live streamed after unwatch: {ev:?}"
        );
    }

    node.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}
