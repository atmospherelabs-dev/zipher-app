use super::*;

async fn spawn_relay() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, zipher_relay::Relay::new(None).router()).await.unwrap();
    });
    format!("http://{addr}")
}

fn temp_dir() -> String {
    let d = std::env::temp_dir().join(format!("zipher-hitl-{}", proto::new_approval_id()));
    std::fs::create_dir_all(&d).unwrap();
    d.to_string_lossy().into_owned()
}

fn input(amount: u64) -> ApprovalInput<'static> {
    ApprovalInput {
        network: "main",
        address: "u1merchant",
        amount,
        fee: 10_000,
        memo: Some("invoice 42"),
        context_id: Some("ctx"),
        tool: "propose_send",
        purchase: None,
    }
}

/// Both sides of a pairing up to the comparison of codes.
async fn answered(dir: &str, relay: &str, route: &PhoneRoute<'_>) -> (PairingSession, StagedPairing) {
    let session = start_pairing(dir, Some(relay), "test agent", route.use_tor).await.unwrap();
    let uri = session.start.uri.clone();
    let poll = async {
        loop {
            if let PairingProgress::Confirm = session.poll().await.unwrap() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    let (staged, ()) = tokio::join!(phone_begin_pairing(&uri, route), poll);
    let staged = staged.unwrap();
    assert!(session.code_matches(&staged.code).await);
    (session, staged)
}

async fn pair(dir: &str, relay: &str, route: &PhoneRoute<'_>) -> PhonePairing {
    let (session, staged) = answered(dir, relay, route).await;
    session.confirm(dir, &staged.code).await.unwrap();
    phone_finish_pairing(&staged, route).await.unwrap().expect("confirmed")
}

#[tokio::test]
async fn agent_and_phone_complete_an_approval_over_a_real_relay() {
    // ZIPHER_TEST_RELAY=<url> runs the same flow against a deployed relay
    // (over Tor unless ZIPHER_TEST_NO_TOR is set).
    let (relay, tor) = match std::env::var("ZIPHER_TEST_RELAY") {
        Ok(url) => (url, std::env::var("ZIPHER_TEST_NO_TOR").is_err()),
        Err(_) => (spawn_relay().await, false),
    };
    let (dir, phone_dir) = (temp_dir(), temp_dir());
    let route = PhoneRoute { state_dir: &phone_dir, use_tor: tor };

    let (session, staged) = answered(&dir, &relay, &route).await;
    assert_eq!(session.start.tor, tor);
    let preview = phone_preview_pairing(&session.start.uri).unwrap();
    assert_eq!(preview.check_code, session.start.check_code);
    assert_eq!(preview.default_relay, relay == DEFAULT_RELAY_URL);
    assert!(!state_path(&dir).exists(), "nothing is saved before the operator confirms");
    assert!(phone_finish_pairing(&staged, &route).await.unwrap().is_none(), "the phone waits too");
    assert!(phone_begin_pairing(&session.start.uri, &route).await.is_err(), "pairing code is single use");
    let check = &session.start.check_code;
    if *check != staged.code {
        assert!(session.confirm(&dir, check).await.is_err(), "the first code does not confirm");
    }
    assert!(session.confirm(&dir, "").await.is_err() && !state_path(&dir).exists());
    let spaced = format!(" {} {}\n", &staged.code[..3], &staged.code[3..]);
    session.confirm(&dir, &spaced).await.unwrap();
    let mut phone = phone_finish_pairing(&staged, &route).await.unwrap().unwrap();
    phone = PhonePairing::from_json(&phone.to_json().unwrap()).unwrap();

    let saved = std::fs::read_to_string(state_path(&dir)).unwrap();
    let secret = session.start.uri.split("&s=").nth(1).unwrap().split('&').next().unwrap();
    assert!(!saved.contains(secret), "pairing secret must not be stored");
    assert!(!saved.contains(&phone.signing_key));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(state_path(&dir)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    // Phone checks before the agent ever wrote today: no error, nothing pending.
    assert!(phone_fetch_requests(&phone, &route).await.unwrap().is_empty());

    // The agent learns where to wake the phone and remembers it.
    assert!(!await_wake_target(&dir, Duration::ZERO).await.unwrap());
    phone_set_wake(&phone, &route, Some((&"ab".repeat(32), true))).await.unwrap();
    assert!(await_wake_target(&dir, Duration::ZERO).await.unwrap());
    assert!(load_state(&dir).unwrap().unwrap().wake.is_some());
    phone_set_wake(&phone, &route, None).await.unwrap();

    let mut big = input(200_000_000);
    big.purchase = Some(Purchase { invoice_id: "inv-1".into(), shop: shop_text("Caf\u{202E}é\n Zec", 96), item: None });
    let req = request_approval(&dir, big).await.unwrap();
    assert!(load_state(&dir).unwrap().unwrap().wake.is_none());
    assert_eq!(req.purchase.as_ref().unwrap().shop.as_deref(), Some("Café Zec"));
    assert_eq!(check_approval(&dir, &req).await.unwrap(), ApprovalOutcome::Pending);
    let open = phone_fetch_requests(&phone, &route).await.unwrap();
    assert_eq!(open, vec![req.clone()]);
    phone_submit_decision(&phone, &open[0], true, &route).await.unwrap();
    for _ in 0..2 {
        assert_eq!(check_approval(&dir, &req).await.unwrap(), ApprovalOutcome::Approved, "a lost reply loses nothing");
    }
    cancel_approval(&dir, &req).await.unwrap();
    assert_eq!(check_approval(&dir, &req).await.unwrap(), ApprovalOutcome::Expired);

    // A decision the phone signed for a different amount is refused, and is
    // not mistaken for the owner saying no.
    let req2 = request_approval(&dir, input(300_000_000)).await.unwrap();
    let mut altered = phone_fetch_requests(&phone, &route).await.unwrap().remove(0);
    altered.amount = 1;
    phone_submit_decision(&phone, &altered, true, &route).await.unwrap();
    assert_eq!(check_approval(&dir, &req2).await.unwrap(), ApprovalOutcome::Invalid);

    let req3 = request_approval(&dir, input(300_000_000)).await.unwrap();
    let r3 = phone_fetch_requests(&phone, &route).await.unwrap().remove(0);
    phone_submit_decision(&phone, &r3, false, &route).await.unwrap();
    assert_eq!(check_approval(&dir, &req3).await.unwrap(), ApprovalOutcome::Rejected);

    // A withdrawn request leaves the phone.
    let req4 = request_approval(&dir, input(1)).await.unwrap();
    cancel_approval(&dir, &req4).await.unwrap();
    assert!(phone_fetch_requests(&phone, &route).await.unwrap().is_empty());

    // Unpairing on the agent is proven to the phone.
    unpair(&dir).await.unwrap();
    assert!(!is_paired(&dir).unwrap());
    let err = phone_fetch_requests(&phone, &route).await.unwrap_err();
    assert_eq!(err.to_string(), UNPAIRED);
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(phone_dir);
}

#[tokio::test]
async fn phone_unpair_stops_the_agent_until_the_operator_acts() {
    let relay = spawn_relay().await;
    let dir = temp_dir();
    let route = PhoneRoute { state_dir: &dir, use_tor: false };
    let phone = pair(&dir, &relay, &route).await;
    phone_unpair(&phone, &route).await.unwrap();
    let err = request_approval(&dir, input(1)).await.unwrap_err();
    assert!(err.to_string().contains("phone unpaired"), "{err}");
    assert!(is_paired(&dir).unwrap(), "payments must not fall back to needing no phone");
    // Remembered without the relay, also for payments that would not have asked.
    assert!(pairing_id(&dir).unwrap().is_none());
    let threshold_only = crate::policy::SpendingPolicy { approve_every_payment: false, ..crate::policy::SpendingPolicy::cautious() };
    crate::policy::save_policy(&dir, &threshold_only).unwrap();
    assert!(crate::policy::load_agent_policy(&dir).unwrap().ask_always);
    pair(&dir, &relay, &route).await;
    assert!(!crate::policy::load_agent_policy(&dir).unwrap().ask_always);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_relay_cannot_pretend_the_other_side_unpaired() {
    let relay = spawn_relay().await;
    let dir = temp_dir();
    let route = PhoneRoute { state_dir: &dir, use_tor: false };
    let phone = pair(&dir, &relay, &route).await;
    // Closed without the agent's proof, as a dishonest relay would.
    let mailbox = phone.mailbox(&route, epoch_of(now_unix())).await.unwrap();
    mailbox.create().await.unwrap();
    mailbox.net.post(&mailbox.url("/revoke"), Some(mailbox.token()), None).await.unwrap();
    let err = phone_fetch_requests(&phone, &route).await.unwrap_err().to_string();
    assert!(err.contains("without proof"), "{err}");
    let err = request_approval(&dir, input(1)).await.unwrap_err().to_string();
    assert!(err.contains("without proof"), "{err}");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_phone_the_operator_does_not_recognise_is_refused() {
    let relay = spawn_relay().await;
    let (dir, phone_dir) = (temp_dir(), temp_dir());
    let route = PhoneRoute { state_dir: &phone_dir, use_tor: false };
    let owner = pair(&dir, &relay, &route).await;
    // Someone who saw the next QR code answers first.
    let (session, intruder) = answered(&dir, &relay, &route).await;
    session.reject().await.unwrap();
    assert!(session.confirm(&dir, &intruder.code).await.is_err());
    let err = phone_finish_pairing(&intruder, &route).await.err().unwrap().to_string();
    assert!(err.contains("refused"), "{err}");
    // The owner's phone still works.
    request_approval(&dir, input(5)).await.unwrap();
    assert_eq!(phone_fetch_requests(&owner, &route).await.unwrap().len(), 1);
    // Pairing again replaces it, and tells it so.
    let newer = pair(&dir, &relay, &route).await;
    assert_eq!(phone_fetch_requests(&owner, &route).await.unwrap_err().to_string(), UNPAIRED);
    assert!(phone_fetch_requests(&newer, &route).await.unwrap().is_empty());
}

#[tokio::test]
async fn unreadable_or_older_pairings_are_not_taken_for_no_phone() {
    let dir = temp_dir();
    assert!(!is_paired(&dir).unwrap());
    for (state, says) in [
        (r#"{"pairing":{"relay_url":"x","root":"a","agent_secret":"b"}}"#, "upgraded"),
        (r#"{"version":2,"pairing":{"relay_url":"x"}}"#, "damaged"),
        (r#"{"version":2,"pair"#, "damaged"),
        ("", "damaged"),
        (r#"{"version":9}"#, "newer"),
    ] {
        std::fs::write(state_path(&dir), state).unwrap();
        let err = is_paired(&dir).unwrap_err().to_string();
        assert!(err.contains(says), "{state}: {err}");
        assert!(request_approval(&dir, input(1)).await.is_err());
    }
    // Version 1 without a phone, and the way out for the operator.
    std::fs::write(state_path(&dir), r#"{"pairing":null}"#).unwrap();
    assert!(!is_paired(&dir).unwrap());
    std::fs::write(state_path(&dir), "damaged").unwrap();
    unpair(&dir).await.unwrap();
    assert!(!is_paired(&dir).unwrap());
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn keys_of_past_days_are_erased_on_both_sides() {
    let relay = spawn_relay().await;
    let dir = temp_dir();
    let route = PhoneRoute { state_dir: &dir, use_tor: false };
    let mut phone = pair(&dir, &relay, &route).await;
    let today = proto::oldest_open_epoch(now_unix());
    // As if paired ten days ago.
    let old = DayChain::new(today - 10, [7; 32]);
    let mut state = load_state(&dir).unwrap().unwrap();
    (state.epoch, state.chain_key) = (today - 10, b64(old.key()));
    save_state(&dir, Some(state)).unwrap();
    (phone.epoch, phone.chain_key) = (today - 10, b64(old.key()));

    assert!(phone.erase_old_keys().unwrap());
    assert!(!phone.erase_old_keys().unwrap());
    let req = request_approval(&dir, input(9)).await.unwrap();
    let state = load_state(&dir).unwrap().unwrap();
    assert_eq!((state.epoch, phone.epoch), (today, today));
    assert_eq!(state.chain_key, phone.chain_key);
    assert_ne!(state.chain_key, b64(old.key()));
    assert_eq!(phone_fetch_requests(&phone, &route).await.unwrap(), vec![req]);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn shop_text_is_cleaned_and_cut() {
    assert_eq!(shop_text("  A\u{200B}  shop\n\nname ", 96).as_deref(), Some("A shop name"));
    assert_eq!(shop_text("éééé", 5).as_deref(), Some("éé"));
    assert_eq!(shop_text("\u{202E}\n", 96), None);
}

/// Manual device check: `ZIPHER_TEST_RELAY=<url> ZIPHER_PAIR_URI_FILE=<path>
/// cargo test -p zipher-engine --lib hitl::tests::manual_phone_flow -- --ignored --nocapture`
/// Pairs with a real phone, sends one request and reports the verified outcome.
#[tokio::test]
#[ignore]
async fn manual_phone_flow() {
    let relay = std::env::var("ZIPHER_TEST_RELAY").expect("ZIPHER_TEST_RELAY");
    let uri_file = std::env::var("ZIPHER_PAIR_URI_FILE").expect("ZIPHER_PAIR_URI_FILE");
    let tor = std::env::var("ZIPHER_TEST_NO_TOR").is_err();
    let dir = temp_dir();
    let session = start_pairing(&dir, Some(&relay), "Claude on MacBook Pro", tor).await.unwrap();
    std::fs::write(&uri_file, &session.start.uri).unwrap();
    println!("check code: {} (tor: {})", session.start.check_code, session.start.tor);
    loop {
        match session.poll().await.unwrap() {
            PairingProgress::Confirm => {
                // Write the code the phone shows into this file.
                let code_file = std::env::var("ZIPHER_CODE_FILE").expect("ZIPHER_CODE_FILE");
                println!("waiting for the phone's code in {code_file}");
                let code = loop {
                    match std::fs::read_to_string(&code_file) {
                        Ok(c) if !c.trim().is_empty() => break c,
                        _ => tokio::time::sleep(Duration::from_millis(500)).await,
                    }
                };
                session.confirm(&dir, &code).await.unwrap();
                break;
            }
            PairingProgress::Expired => panic!("pairing expired"),
            PairingProgress::Waiting => tokio::time::sleep(Duration::from_secs(2)).await,
        }
    }
    let _ = std::fs::remove_file(&uri_file);
    println!("paired");
    let mut ask = input(150_000_000);
    ask.address = "u1qx7k3m9wz2vpr5hd8lyn4ecaf6tjgs0ux3wq8m2n7vldk9pz4h6rc5ty8gj2fe3sa0kw7xnl";
    ask.memo = Some("Invoice #1042 — hosting for December");
    let req = request_approval(&dir, ask).await.unwrap();
    println!("request sent");
    loop {
        match check_approval(&dir, &req).await.unwrap() {
            ApprovalOutcome::Pending => tokio::time::sleep(Duration::from_secs(2)).await,
            other => {
                println!("outcome: {other:?}");
                break;
            }
        }
    }
    if let Ok(secs) = std::env::var("ZIPHER_TEST_KEEP_PAIRED_SECS") {
        tokio::time::sleep(Duration::from_secs(secs.parse().unwrap_or(120))).await;
    }
    unpair(&dir).await.unwrap();
}

/// Manual check: sends one more request on a pairing that `manual_phone_flow`
/// keeps open (`ZIPHER_TEST_KEEP_PAIRED_SECS`), so answering can be tried
/// again without pairing again.
#[tokio::test]
#[ignore]
async fn manual_phone_ask() {
    let dir = std::env::var("ZIPHER_TEST_PAIRED_DIR").expect("ZIPHER_TEST_PAIRED_DIR");
    let mut ask = input(20_000_000);
    ask.address = "u1qx7k3m9wz2vpr5hd8lyn4ecaf6tjgs0ux3wq8m2n7vldk9pz4h6rc5ty8gj2fe3sa0kw7xnl";
    ask.memo = Some("Invoice #1042 — hosting for December");
    let req = request_approval(&dir, ask).await.unwrap();
    println!("request sent");
    loop {
        match check_approval(&dir, &req).await.unwrap() {
            ApprovalOutcome::Pending => tokio::time::sleep(Duration::from_secs(2)).await,
            other => {
                println!("outcome: {other:?}");
                break;
            }
        }
    }
}
