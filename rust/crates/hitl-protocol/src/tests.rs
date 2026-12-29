use super::*;

const NOW: u64 = 1_800_000_000;

fn request(now: u64) -> ApprovalRequest {
    ApprovalRequest {
        approval_id: new_approval_id(),
        network: "main".into(),
        address: "u1testaddress".into(),
        amount: 150_000_000,
        fee: 10_000,
        memo: Some("Paiement facture n°42 — merci".into()),
        context_id: Some("ctx-7".into()),
        tool: "propose_send".into(),
        purchase: None,
        created_at: now,
        expires_at: now + 300,
    }
}

fn offer() -> (AgentSecret, PairingOffer) {
    let agent = AgentSecret::generate();
    let offer = PairingOffer::new("https://relay.example", "laptop agent", &agent).unwrap();
    (agent, offer)
}

/// Both sides' results and the phone's signing key.
fn pair() -> (Paired, Paired, PhoneSigner) {
    let (agent, offer) = offer();
    let (phone, commit) = PhonePairing::start(PairingOffer::from_uri(&offer.to_uri()).unwrap());
    let (answer, nonce) = AgentPairing::answer(&offer, &commit, NOW).unwrap();
    let (signer, theirs, reveal) = phone.reveal(&nonce, NOW).unwrap();
    let ours = answer.finish(&offer, &agent, &reveal).unwrap();
    (ours, theirs, signer)
}

#[test]
fn pairing_gives_both_sides_the_same_code_and_keys() {
    let (ours, theirs, signer) = pair();
    assert_eq!(ours.code, theirs.code);
    assert_eq!(ours.code.len(), 6);
    assert_eq!(ours.phone_signing, signer.public());
    assert_eq!(ours.agent_public, theirs.agent_public);
    let (a, b) = (ours.chain.day(epoch_of(NOW)).unwrap(), theirs.chain.day(epoch_of(NOW)).unwrap());
    assert_eq!(a.channel_id, b.channel_id);
    assert_eq!(*a.agent_token, *b.agent_token);
    assert_eq!(*a.to_phone, *b.to_phone);
    assert_ne!(*a.to_phone, *a.to_agent);
    assert_ne!(*a.agent_token, *a.phone_token);

    // The operator's answer cannot be made up or flipped.
    assert!(verify_pair_result(theirs.confirm_key(), &ours.result(true)).unwrap());
    assert!(!verify_pair_result(theirs.confirm_key(), &ours.result(false)).unwrap());
    let mut flipped = ours.result(false);
    flipped.accepted = true;
    assert!(verify_pair_result(theirs.confirm_key(), &flipped).is_err());
}

#[test]
fn a_phone_cannot_change_its_keys_after_committing() {
    // The attack on v1: see the owner's keys, then search for other keys with
    // the same code. The keys are now fixed before the code can be known.
    let (agent, offer) = offer();
    let (_first, commit) = PhonePairing::start(offer.clone());
    let (answer, nonce) = AgentPairing::answer(&offer, &commit, NOW).unwrap();
    let (other, _) = PhonePairing::start(offer.clone());
    let (_, _, reveal) = other.reveal(&nonce, NOW).unwrap();
    let err = answer.finish(&offer, &agent, &reveal).err().unwrap().to_string();
    assert!(err.contains("changed its keys"), "{err}");
}

#[test]
fn someone_in_the_middle_shows_different_codes() {
    // Holds the QR code and the relay: pairs with each side separately.
    let (agent, offer) = offer();
    let (owner, owner_commit) = PhonePairing::start(offer.clone());
    let (_, nonce_for_owner) = AgentPairing::answer(&offer, &owner_commit, NOW).unwrap();
    let (_, owner_view, _) = owner.reveal(&nonce_for_owner, NOW).unwrap();

    let (fake, fake_commit) = PhonePairing::start(offer.clone());
    let (answer, nonce) = AgentPairing::answer(&offer, &fake_commit, NOW).unwrap();
    let (_, _, fake_reveal) = fake.reveal(&nonce, NOW).unwrap();
    let agent_view = answer.finish(&offer, &agent, &fake_reveal).unwrap();
    assert_ne!(*owner_view.chain.key(), *agent_view.chain.key());
    // One chance in a million per attempt; compare the full transcript-bound
    // answer too, which never matches.
    assert!(verify_pair_result(owner_view.confirm_key(), &agent_view.result(true)).is_err());
}

#[test]
fn the_qr_code_alone_opens_nothing_after_pairing() {
    let (agent, offer) = offer();
    let (phone, commit) = PhonePairing::start(offer.clone());
    let (answer, nonce) = AgentPairing::answer(&offer, &commit, NOW).unwrap();
    let (_, _, reveal) = phone.reveal(&nonce, NOW).unwrap();
    let paired = answer.finish(&offer, &agent, &reveal).unwrap();
    // Everything on the wire plus the QR code, but neither side's secret.
    let public = PhonePublic { x25519: unb64(&reveal.phone_x25519).unwrap(), ed25519: unb64(&reveal.phone_ed25519).unwrap() };
    let (an, pn) = (unb64(&nonce.nonce).unwrap(), unb64(&reveal.nonce).unwrap());
    let guess = Paired::derive(&offer, &AgentSecret::generate().0, &public.x25519, &public, &an, &pn, nonce.epoch).unwrap();
    let e = epoch_of(NOW);
    assert_ne!(guess.chain.day(e).unwrap().channel_id, paired.chain.day(e).unwrap().channel_id);
    assert_ne!(*guess.chain.day(e).unwrap().phone_token, *paired.chain.day(e).unwrap().phone_token);
}

#[test]
fn pairing_messages_need_the_qr_code_and_a_sane_clock() {
    let (_, offer) = offer();
    let (_, other) = self::offer();
    let (_, commit) = PhonePairing::start(other);
    assert!(AgentPairing::answer(&offer, &commit, NOW).is_err());

    let (phone, commit) = PhonePairing::start(offer.clone());
    let (_, mut nonce) = AgentPairing::answer(&offer, &commit, NOW).unwrap();
    nonce.epoch += 1;
    assert!(phone.reveal(&nonce, NOW).is_err(), "the start day is authenticated");
    let (phone, commit) = PhonePairing::start(offer.clone());
    let (_, nonce) = AgentPairing::answer(&offer, &commit, NOW).unwrap();
    assert!(phone.reveal(&nonce, NOW + 5 * EPOCH_SECS).is_err());
}

#[test]
fn old_days_cannot_be_reopened() {
    let (mut ours, theirs, _) = pair();
    let start = ours.chain.epoch();
    let before = ours.chain.day(start).unwrap().channel_id;
    let next = ours.chain.day(start + 9).unwrap().channel_id;
    assert_ne!(before, next);
    assert!(ours.chain.advance_to(start + 9).unwrap());
    assert!(!ours.chain.advance_to(start + 9).unwrap(), "nothing new to save");
    assert!(!ours.chain.advance_to(start + 1).unwrap(), "never goes back");
    // Same mailbox as the side that has not advanced yet, but no way back.
    assert_eq!(ours.chain.day(start + 9).unwrap().channel_id, theirs.chain.day(start + 9).unwrap().channel_id);
    assert!(ours.chain.day(start + 8).is_err());
    assert!(ours.chain.day(start + 9 + MAX_EPOCH_JUMP + 1).is_err());
    let restored = DayChain::new(ours.chain.epoch(), *ours.chain.key());
    assert_eq!(restored.day(start + 9).unwrap().channel_id, next);
    // Just after midnight, yesterday's requests may still be open.
    assert_eq!(oldest_open_epoch(EPOCH_SECS * 10 + 60), 9);
    assert_eq!(oldest_open_epoch(EPOCH_SECS * 10 + 700), 10);
}

#[test]
fn pairing_uri_round_trips() {
    let agent = AgentSecret::generate();
    let offer = PairingOffer::new("https://relay.example/", "Mon agent ✓", &agent).unwrap();
    let parsed = PairingOffer::from_uri(&offer.to_uri()).unwrap();
    assert_eq!(parsed.relay_url, "https://relay.example");
    assert_eq!(parsed.agent_name, "Mon agent ✓");
    assert_eq!(parsed.check_code(), offer.check_code());
    assert_eq!(*parsed.tokens().agent, *offer.tokens().agent);
    assert_ne!(*offer.tokens().agent, *offer.tokens().phone);
    let dup = format!("{}&c={}", offer.to_uri(), b64(&[0u8; 16]));
    assert!(PairingOffer::from_uri(&dup).is_err());
    let old = offer.to_uri().replace("v=2", "v=1");
    assert!(PairingOffer::from_uri(&old).err().unwrap().to_string().contains("older Zipher"));
    assert!(PairingOffer::new("https://relay.example", "Claude\u{202E}", &agent).is_err());
}

#[test]
fn relay_urls_are_plain_origins() {
    for good in ["https://relay.example", "https://relay.example:8443", "http://127.0.0.1:8080", "http://localhost", "http://[::1]:8787"] {
        assert!(relay_host(good).is_ok(), "{good}");
    }
    for bad in [
        "http://relay.example", "https://user@relay.example", "https://relay.example/path", "https://relay.example?x",
        "https://relay.example#x", "https://", "https://relay.example:", "https://relay.example:0", "https://relay.example:99999",
        "http://127.0.0.1@evil.example", "http://127.0.0.1.evil.example", "http://localhost:80@evil.example", "http://[::1]evil.example",
        "https://relay.exam\u{200B}ple", "https://relay example", "ftp://relay.example", "https://a\\b",
    ] {
        assert!(relay_host(bad).is_err(), "{bad}");
    }
    assert_eq!(relay_host("https://relay.example:8443").unwrap(), "relay.example");
}

#[test]
fn approval_round_trip_and_signature_binding() {
    let (ours, theirs, phone) = pair();
    let e = epoch_of(NOW);
    let (a, p) = (ours.chain.day(e).unwrap(), theirs.chain.day(e).unwrap());
    let req = request(NOW);
    let opened = open_request(&p, &req.approval_id, &seal_request(&a, &req).unwrap()).unwrap();
    assert_eq!(opened, req);

    let d = sign_decision(&phone, &theirs.agent_public, &opened, true, NOW + 20);
    let got = open_decision(&a, &req.approval_id, &seal_decision(&p, &d).unwrap()).unwrap();
    let verify = |r: &ApprovalRequest, d: &Decision, now| verify_decision(&ours.agent_public, &ours.phone_signing, r, d, now);
    assert!(verify(&req, &got, NOW + 30).unwrap());

    // A signature is only valid for the exact payment the signer holds.
    type Change = fn(&mut ApprovalRequest);
    let changes: [Change; 10] = [
        |r| r.amount += 1,
        |r| r.fee += 1,
        |r| r.address = "u1attacker".into(),
        |r| r.memo = None,
        |r| r.context_id = Some("other".into()),
        |r| r.tool = "pay_invoice".into(),
        |r| r.network = "test".into(),
        |r| r.expires_at += 1,
        |r| r.created_at -= 1,
        |r| r.purchase = Some(Purchase { invoice_id: "i".into(), shop: None, item: None }),
    ];
    for change in changes {
        let mut other = req.clone();
        change(&mut other);
        assert!(verify(&other, &got, NOW + 30).is_err());
    }

    let mut flipped = got.clone();
    flipped.approved = false;
    assert!(verify(&req, &flipped, NOW + 30).is_err());
    assert!(verify(&req, &got, NOW + 301).is_err(), "expired on the signer's clock");
    let stranger = sign_decision(&PhoneKeys::generate().into_signer(), &ours.agent_public, &req, true, NOW + 20);
    assert!(verify(&req, &stranger, NOW + 30).is_err());
    let elsewhere = sign_decision(&phone, &AgentSecret::generate().public(), &req, true, NOW + 20);
    assert!(verify(&req, &elsewhere, NOW + 30).is_err());
}

#[test]
fn a_phone_clock_that_is_off_does_not_lose_an_approval() {
    let (ours, _, phone) = pair();
    let req = request(NOW);
    let at = |t: u64| {
        let d = sign_decision(&phone, &ours.agent_public, &req, true, t);
        verify_decision(&ours.agent_public, &ours.phone_signing, &req, &d, NOW + 5)
    };
    assert!(at(NOW - 120).unwrap());
    assert!(at(NOW + 400).unwrap());
    assert!(at(NOW - 3600).is_err());
}

#[test]
fn ciphertexts_are_bound_to_direction_day_kind_and_id() {
    let (ours, _, phone) = pair();
    let e = epoch_of(NOW);
    let (day, tomorrow) = (ours.chain.day(e).unwrap(), ours.chain.day(e + 1).unwrap());
    let req = request(NOW);
    let sealed = seal_request(&day, &req).unwrap();
    assert!(open_request(&tomorrow, &req.approval_id, &sealed).is_err());
    assert!(open_request(&day, &new_approval_id(), &sealed).is_err());
    assert!(open_decision(&day, &req.approval_id, &sealed).is_err(), "no reflection");
    let mut tampered = sealed.clone();
    let mut ct = B64.decode(tampered.ciphertext.as_bytes()).unwrap();
    ct[0] ^= 1;
    tampered.ciphertext = b64(&ct);
    assert!(open_request(&day, &req.approval_id, &tampered).is_err());
    let wire = serde_json::to_string(&sealed).unwrap();
    assert!(!wire.contains("u1testaddress") && !wire.contains("150000000"));

    // Unpairing is proven by the side that did it, for that day only.
    let bye = seal_unpair(&day, Side::Agent).unwrap();
    assert!(verify_unpair(&day, Side::Agent, &bye));
    assert!(!verify_unpair(&day, Side::Phone, &bye));
    assert!(!verify_unpair(&tomorrow, Side::Agent, &bye));
    let decision = seal_decision(&day, &sign_decision(&phone, &ours.agent_public, &req, false, NOW)).unwrap();
    assert!(!verify_unpair(&day, Side::Phone, &decision));

    let target = Some(wire::WakeTarget { platform: "apns".into(), token: "ab".repeat(32), sandbox: false });
    assert_eq!(open_wake(&day, &seal_wake(&day, &target).unwrap()).unwrap(), target);
    assert_eq!(open_wake(&day, &seal_wake(&day, &None).unwrap()).unwrap(), None);
    assert!(open_wake(&day, &bye).is_err());
}

#[test]
fn ciphertext_length_reveals_nothing() {
    let (ours, _, phone) = pair();
    let day = ours.chain.day(epoch_of(NOW)).unwrap();
    let len = |s: &Sealed| B64.decode(s.ciphertext.as_bytes()).unwrap().len();
    let mut small = request(NOW);
    (small.memo, small.context_id, small.amount) = (None, None, 1);
    // The largest request that validates, with every byte needing an escape.
    let mut big = request(NOW);
    big.memo = Some("\"".repeat(MAX_MEMO_BYTES));
    big.context_id = Some("\"".repeat(MAX_CONTEXT_LEN));
    big.address = "a".repeat(MAX_ADDRESS_LEN);
    big.tool = "t".repeat(MAX_TOOL_LEN);
    big.amount = u64::MAX / 2;
    big.fee = u64::MAX / 2;
    big.purchase = Some(Purchase {
        invoice_id: "\"".repeat(MAX_INVOICE_LEN),
        shop: Some("\"".repeat(MAX_SHOP_LEN)),
        item: Some("\"".repeat(MAX_ITEM_LEN)),
    });
    let (a, b) = (seal_request(&day, &small).unwrap(), seal_request(&day, &big).unwrap());
    assert_eq!(len(&a), len(&b));
    assert!(b.ciphertext.len() <= wire::MAX_BLOB_CHARS);
    assert_eq!(open_request(&day, &big.approval_id, &b).unwrap(), big);

    let answer = |yes| seal_decision(&day, &sign_decision(&phone, &ours.agent_public, &small, yes, NOW + 1)).unwrap();
    assert_eq!(len(&answer(true)), len(&answer(false)));
    let target = Some(wire::WakeTarget { platform: "apns".into(), token: "a".repeat(200), sandbox: true });
    assert_eq!(len(&seal_wake(&day, &target).unwrap()), len(&seal_wake(&day, &None).unwrap()));
}

#[test]
fn requests_are_validated() {
    let check = |change: fn(&mut ApprovalRequest)| {
        let mut r = request(NOW);
        change(&mut r);
        r.validate()
    };
    assert!(check(|_| {}).is_ok());
    assert!(check(|r| r.expires_at = NOW + MAX_REQUEST_TTL_SECS + 1).is_err());
    assert!(check(|r| r.memo = Some("x".repeat(MAX_MEMO_BYTES + 1))).is_err());
    assert!(check(|r| r.address = "u1 evil".into()).is_err());
    assert!(check(|r| r.memo = Some("Invoice 42\nThanks — café".into())).is_ok());
    // Text that could fake what the approval screen says is refused.
    for bad in ["pay\u{202E}321", "a\u{200B}b", "x\ry", "tab\there", "a\u{3164}b", "a\u{E0041}b"] {
        let mut r = request(NOW);
        r.memo = Some(bad.into());
        assert!(r.validate().is_err(), "{bad:?}");
        let mut r = request(NOW);
        r.purchase = Some(Purchase { invoice_id: "i1".into(), shop: Some(bad.into()), item: None });
        assert!(r.validate().is_err(), "{bad:?}");
    }
    assert!(is_public_address("t1abc") && is_public_address("tex1abc") && is_public_address("tmabc"));
    assert!(!is_public_address("u1abc") && !is_public_address("zs1abc") && !is_public_address("utest1abc"));
}

#[test]
fn weak_keys_are_refused() {
    let (agent, offer) = offer();
    let zero = PhonePublic { x25519: [0; 32], ed25519: PhoneKeys::generate().public().ed25519 };
    assert!(Paired::derive(&offer, &agent.0, &zero.x25519, &zero, &[1; 32], &[2; 32], 1).is_err());
    let signer = PhoneKeys::generate().into_signer();
    assert_eq!(PhoneSigner::from_bytes(&signer.to_bytes()).public(), signer.public());
}

#[test]
fn registration_needs_work_and_tokens_compare() {
    let c = [7u8; 16];
    let n = solve_pow(&c, 12);
    assert!(pow_ok(&c, n, 12));
    assert!(!pow_ok(&[8u8; 16], n, 12) || !pow_ok(&[9u8; 16], n, 12));
    let t = [7u8; 32];
    let h = token_hash(&t);
    assert!(token_matches(&t, &h));
    assert!(!token_matches(&[8u8; 32], &h));
    assert!(!token_matches(b"short", &h));
}
