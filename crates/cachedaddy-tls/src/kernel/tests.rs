use super::*;

#[test]
fn records_are_told_apart_by_type_and_content() {
    assert_eq!(classify(APPLICATION_DATA, b"GET /", 5), Received::Data(5));
    assert_eq!(classify(APPLICATION_DATA, b"", 0), Received::Closed);
    assert_eq!(classify(ALERT, &CLOSE_NOTIFY, 2), Received::Closed);
    // A fatal decrypt_error (51).
    assert_eq!(classify(ALERT, &[2, 51], 2), Received::Alert(51));
    assert_eq!(classify(ALERT, &[1], 1), Received::Unexpected(ALERT));
    // KeyUpdate, update_requested.
    assert_eq!(
        classify(HANDSHAKE, &[24, 0, 0, 1, 1], 5),
        Received::KeyUpdate
    );
    // A NewSessionTicket, which no client sends.
    assert_eq!(
        classify(HANDSHAKE, &[4, 0, 0, 0], 4),
        Received::Unexpected(HANDSHAKE)
    );
    assert_eq!(classify(20, &[1], 1), Received::Unexpected(20));
}

#[test]
fn the_record_type_control_message_is_a_cmsghdr_and_one_byte() {
    let control = record_type_control(ALERT);
    if cfg!(target_pointer_width = "64") {
        assert_eq!(control.len(), 24, "CMSG_SPACE(1) on 64-bit");
        let mut expected = [0u8; 24];
        expected[..8].copy_from_slice(&17u64.to_ne_bytes());
        expected[8..12].copy_from_slice(&282i32.to_ne_bytes());
        expected[12..16].copy_from_slice(&1i32.to_ne_bytes());
        expected[16] = ALERT;
        assert_eq!(control, expected);
    } else {
        assert_eq!(control.len(), 16, "CMSG_SPACE(1) on 32-bit");
        assert_eq!(control[12], ALERT);
    }
}

#[test]
fn the_summary_says_what_the_kernel_takes() {
    assert_eq!(
        summary(&Support::unavailable("no module")),
        "unavailable: no module; TLS is encrypted in user space"
    );
    let all = Support {
        unavailable: None,
        ciphers: [true; 3],
    };
    assert_eq!(
        summary(&all),
        "available for TLS 1.3 with AES-128-GCM, AES-256-GCM, ChaCha20-Poly1305"
    );
    let some = Support {
        unavailable: None,
        ciphers: [true, true, false],
    };
    assert_eq!(
        summary(&some),
        "available for TLS 1.3 with AES-128-GCM, AES-256-GCM (not ChaCha20-Poly1305: such \
         connections stay in user space)"
    );
    assert!(
        summary(&Support {
            unavailable: None,
            ciphers: [false; 3],
        })
        .starts_with("unavailable")
    );
}

#[test]
fn counters_are_per_listener_and_by_reason() {
    let mine = Counts::for_listener("kernel-unit");
    mine.moved();
    mine.fell_back(Fallback::Http2);
    mine.fell_back(Fallback::Http2);
    mine.closed(Close::KeyUpdate);
    let again = Counts::for_listener("kernel-unit");
    assert_eq!(again.connections(), 1);
    assert_eq!(again.fallbacks(Fallback::Http2), 2);
    assert_eq!(again.fallbacks(Fallback::Cipher), 0);
    assert_eq!(again.closes(Close::KeyUpdate), 1);
    assert_eq!(again.closes(Close::Limit), 0);
    assert!(
        super::counts()
            .iter()
            .any(|c| c.listener() == "kernel-unit")
    );
    let names: Vec<_> = Fallback::ALL.iter().map(|f| f.as_str()).collect();
    assert_eq!(
        names,
        ["unavailable", "cipher", "version", "http2", "failed"]
    );
    assert_eq!(Close::Limit.as_str(), "limit");
}

#[test]
fn a_probe_again_finds_kernel_tls_loaded_since_and_keeps_it() {
    let probes = Probes::new();
    let runs = std::cell::Cell::new(0);
    let missing = || {
        runs.set(runs.get() + 1);
        Support::unavailable("no module")
    };
    let loaded = || {
        runs.set(runs.get() + 1);
        Support {
            unavailable: None,
            ciphers: [true; 3],
        }
    };
    assert!(probes.get(missing).why_unavailable().is_some());
    assert_eq!(runs.get(), 1);
    // Still missing: nothing changes.
    assert_eq!(probes.again(missing), None);
    assert!(probes.get(loaded).why_unavailable().is_some());
    assert_eq!(runs.get(), 2, "probed again, and get kept what it had");
    // Loaded since: found, and what get says from then on.
    let found = probes.again(loaded).expect("found once loaded");
    assert!(found.why_unavailable().is_none());
    assert!(probes.get(missing).why_unavailable().is_none());
    assert_eq!(runs.get(), 3);
    // Found: never probed again.
    assert_eq!(probes.again(missing), None);
    assert!(probes.get(missing).why_unavailable().is_none());
    assert_eq!(runs.get(), 3);
}

#[test]
fn a_probe_again_after_kernel_tls_was_found_at_first_does_nothing() {
    let probes = Probes::new();
    let available = Support {
        unavailable: None,
        ciphers: [true, true, false],
    };
    assert_eq!(probes.get(|| available.clone()), &available);
    assert_eq!(
        probes.again(|| unreachable!("probed again with kernel TLS found")),
        None
    );
    assert_eq!(probes.get(|| unreachable!("probed again")), &available);
}
