use super::*;

fn golden() -> Value {
    serde_json::from_str(include_str!("wire-golden.json")).unwrap()
}
fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}
fn unhex(value: &Value) -> Vec<u8> {
    value
        .as_str()
        .unwrap()
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}
#[test]
fn swift_wire() {
    let g = golden();
    let mut buf = vec![];
    for s in g["client"].as_array().unwrap() {
        let s = s.as_str().unwrap();
        let bytes = frame(1, s.as_bytes());
        for b in &bytes[..bytes.len() - 1] {
            buf.push(*b);
            assert!(next(&mut buf, HANDSHAKE_MAX).unwrap().is_none())
        }
        buf.push(*bytes.last().unwrap());
        let msg = message(&next(&mut buf, HANDSHAKE_MAX).unwrap().unwrap()).unwrap();
        let v: Value = serde_json::from_str(s).unwrap();
        let actual = serde_json::to_value(msg).unwrap();
        fn normalize(v: &mut Value) {
            match v {
                Value::Object(obj) => obj.values_mut().for_each(normalize),
                Value::Number(n) => *v = json!(n.as_f64().unwrap()),
                _ => {}
            }
        }
        let (mut a, mut b) = (v, actual);
        normalize(&mut a);
        normalize(&mut b);
        assert_eq!(a, b);
    }
    for s in g["host"].as_array().unwrap() {
        let s = s.as_str().unwrap();
        assert_eq!(
            json_frame(serde_json::from_str(s).unwrap()),
            frame(1, s.as_bytes())
        )
    }
    assert_eq!(
        hex(&{
            let mut frame = packet(5, 1, &[&[1, 2], &[3]], &[9, 8, 7]);
            crate::fast::set_rect(&mut frame, [10., 20., 640., 360.]);
            frame
        }),
        g["videoFrame"]
    );
    assert_eq!(hex(&packet(6, 3, &[&[1], &[2]], &[4])), g["h264Frame"]);
    assert_eq!(hex(&identified_frame(4, 7, &[1, 2, 3])), g["audioFrame"]);
    assert_eq!(hex(&identified_frame(5, 8, &[4, 5])), g["blobFrame"]);
}

#[test]
fn swift_channel() {
    let g: Value = serde_json::from_str(include_str!("../Shared/protocol2-golden.json")).unwrap();
    let secret = StaticSecret::from(Key::try_from(unhex(&g["hostSecret"])).unwrap());
    let host = PublicKey::from(&secret).to_bytes();
    let client = unhex(&g["clientKey"]).try_into().unwrap();
    let nc = unhex(&g["clientNonce"]).try_into().unwrap();
    let nh = unhex(&g["hostNonce"]).try_into().unwrap();
    assert_eq!(hex(&host), g["hostKey"]);
    assert_eq!(hex(&commit(&host, &client, &nh)), g["commit"]);
    assert!(Secrets::host(&secret, &[0; 32], Mode::Auth, &nc, &nh).is_err());
    for case in g["cases"].as_array().unwrap() {
        let mode = serde_json::from_value(case["mode"].clone()).unwrap();
        let s = Secrets::host(&secret, &client, mode, &nc, &nh).unwrap();
        assert_eq!(hex(&s.transcript), case["transcript"]);
        assert_eq!(hex(&s.client_to_host), case["clientToHost"]);
        assert_eq!(hex(&s.host_to_client), case["hostToClient"]);
        assert_eq!(hex(&s.registration), case["registration"]);
        assert_eq!(s.code, case["code"]);
        assert_eq!(hex(&s.proof(&s.registration, false)), case["clientProof"]);
        assert_eq!(hex(&s.proof(&s.registration, true)), case["hostProof"]);
        let mut send = Sealed::new(&s.client_to_host);
        let mut recv = Sealed::new(&s.client_to_host);
        for (body, sealed) in g["framePlaintexts"]
            .as_array()
            .unwrap()
            .iter()
            .zip(case["sealedClientFrames"].as_array().unwrap())
        {
            let plain = frame(1, body.as_str().unwrap().as_bytes());
            let sealed = unhex(sealed);
            assert_eq!(send.seal(&plain, HANDSHAKE_MAX).unwrap(), sealed);
            assert_eq!(recv.open(&sealed).unwrap(), plain);
        }
        let first = unhex(&case["sealedClientFrames"][0]);
        for index in [3, 4, 5, first.len() - 1] {
            let mut changed = first.clone();
            changed[index] ^= 1;
            assert!(Sealed::new(&s.client_to_host).open(&changed).is_err());
        }
        assert!(
            Sealed::new(&s.client_to_host)
                .open(&unhex(&case["sealedClientFrames"][1]))
                .is_err()
        );
        assert!(recv.open(&first).is_err());
        assert!(recv.open(&frame(1, &[0; 32])).is_err());
    }
}

#[test]
fn pairing_window() {
    let mut p = PairWindow::new(0);
    assert!(p.reserve(1, 0));
    assert!(!p.reserve(2, 0));
    assert!(!p.reveal(2, 0));
    assert!(!p.ended(1));
    assert!(p.reserve(2, 0));
    assert!(p.reveal(2, 0));
    assert!(!p.reveal(2, 0));
    assert!(p.protected(2));
    assert!(p.ended(2));
    assert!(!p.reserve(3, 0));
    let mut expired = PairWindow::new(0);
    assert!(expired.reserve(1, 179_999));
    assert!(!expired.reveal(1, 180_000));
}

#[test]
fn eviction_limits() {
    let one = Ipv4Addr::new(100, 64, 0, 1);
    let two = Ipv4Addr::new(100, 64, 0, 2);
    assert_eq!(evict([(0, one, false)].into_iter(), one), Ok(None));
    assert_eq!(
        evict([(0, one, false), (1, one, false)].into_iter(), one),
        Ok(Some(0))
    );
    assert_eq!(
        evict([(0, one, true), (1, one, false)].into_iter(), one),
        Ok(Some(1))
    );
    let others = (0..8).map(|i| (i, Ipv4Addr::new(100, 64, 0, i as u8 + 10), i == 0));
    assert_eq!(evict(others.clone().take(7), two), Ok(None));
    assert_eq!(evict(others, two), Ok(Some(1)));
}

#[test]
fn order_and_version() {
    let g = golden();
    let entries = g["client"].as_array().unwrap();
    let frames: Vec<_> = entries
        .iter()
        .map(|v| frame(1, v.as_str().unwrap().as_bytes()))
        .collect();
    for (stage, expected) in [
        (Stage::Hello, 0),
        (Stage::Reveal(Mode::Pair), 1),
        (Stage::Auth, 2),
        (Stage::Pair, 3),
        (Stage::Confirm, usize::MAX),
        (Stage::Active, 4),
    ] {
        for (i, f) in frames[..5].iter().enumerate() {
            assert_eq!(stage.read(f).is_ok(), i == expected);
        }
    }
    assert!(matches!(
        Stage::Hello.read(&json_frame(json!({"hello":{"version":1}}))),
        Err(Some("version"))
    ));
    assert!(
        Stage::Hello
            .read(&json_frame(json!({"hello":{"version":2}})))
            .is_err()
    );
    assert!(valid_label("iPhone 太郎", 256));
    assert!(!valid_label("bad\u{202e}name", 256));
    assert!(!valid_label("太郎", 5));
}

#[test]
fn replacement_and_proofs() {
    let private = StaticSecret::from([2; 32]);
    let remote = PublicKey::from(&StaticSecret::from([3; 32])).to_bytes();
    let pair = Secrets::host(&private, &remote, Mode::Pair, &[1; 32], &[2; 32]).unwrap();
    let auth = Secrets::host(&private, &remote, Mode::Auth, &[3; 32], &[4; 32]).unwrap();
    let welcome = auth.welcome(&pair.registration, "host", "PC");
    let mut expected: Value = serde_json::from_str(golden()["host"][3].as_str().unwrap()).unwrap();
    expected["welcome"]["mac"] = json!(b64(&auth.proof(&pair.registration, true)));
    assert_eq!(welcome, expected);
    let old = [9; 32];
    let mut phones = Phones::from([("id".into(), ("old".into(), old))]);
    let old_proof = b64(&auth.proof(&old, false));
    let new_proof = b64(&auth.proof(&pair.registration, false));
    assert_eq!(auth.authenticated_key(&phones, "id", &old_proof), Some(old));
    pair.register(&mut phones, "id".into(), "new".into());
    assert_eq!(phones.len(), 1);
    assert_eq!(phones["id"].0, "new");
    assert_eq!(auth.authenticated_key(&phones, "id", &old_proof), None);
    assert_eq!(
        auth.authenticated_key(&phones, "id", &new_proof),
        Some(pair.registration)
    );
    assert_eq!(auth.authenticated_key(&phones, "other", &new_proof), None);
}

#[test]
fn flow_control_and_frame_lengths() {
    let mut w = Window::default();
    for _ in 0..4 {
        w.send();
    }
    w.ack(5);
    assert!(!w.ready());
    w.ack(2);
    w.send();
    w.send();
    assert!(!w.ready());
    w.restart();
    assert_eq!(w.send(), 7);
    for mut b in [vec![0; 4], vec![0, 0, 16, 1]] {
        assert!(next(&mut b, HANDSHAKE_MAX).is_err())
    }
    let mut buf = frame(1, br#"{"move":{"dx":1e300,"dy":0}}"#);
    buf.extend(frame(1, br#"{"ping":{"_0":42}}"#));
    let mut msg = || message(&next(&mut buf, CONTROL_MAX).unwrap().unwrap());
    assert!(!msg().unwrap().valid_input());
    assert!(matches!(msg(), Ok(Msg::Ping { _0: 42 })));
    assert!(buf.is_empty());
    let bounded = Config {
        fps: 99,
        max_width: -1,
        bitrate: 0,
    }
    .bounded();
    assert_eq!(
        (bounded.fps, bounded.max_width, bounded.bitrate),
        (99, 320, 250000)
    );
}

#[test]
fn high_rate_frame_window() {
    for (fps, limit) in [(1, 4), (30, 4), (60, 8), (90, 12), (120, 16)] {
        let mut window = Window::default();
        for _ in 0..limit {
            assert!(window.ready_at(fps));
            window.send();
        }
        assert!(!window.ready_at(fps));
        window.ack(1);
        assert!(window.ready_at(fps));
    }
    assert_eq!(
        Config {
            fps: 240,
            ..Config::default()
        }
        .bounded()
        .fps,
        120
    );
}

#[test]
fn h264() {
    assert_eq!(
        Avc::default()
            .convert(1, &[0, 0, 0, 1, 103, 2, 0, 0, 1, 104, 3, 0, 0, 1, 101, 4])
            .unwrap(),
        packet(1, 3, &[&[103, 2], &[104, 3]], &[0, 0, 0, 2, 101, 4])
    );
}
