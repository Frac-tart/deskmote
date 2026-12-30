use super::*;
use crate::protocol::{Mode, Secrets};
use serde_json::Value;
use std::collections::BTreeMap;
use x25519_dalek::StaticSecret;

fn hex(value: &Value) -> Vec<u8> {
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

fn golden() -> Value {
    serde_json::from_str(include_str!("fast-golden.json")).unwrap()
}

fn keys() -> Secrets {
    let g: Value = serde_json::from_str(include_str!("../Shared/protocol2-golden.json")).unwrap();
    Secrets::host(
        &StaticSecret::from(Key::try_from(hex(&g["hostSecret"])).unwrap()),
        &hex(&g["clientKey"]).try_into().unwrap(),
        Mode::Auth,
        &hex(&g["clientNonce"]).try_into().unwrap(),
        &hex(&g["hostNonce"]).try_into().unwrap(),
    )
    .unwrap()
}

#[test]
fn udp_matches_swift_and_accepts_only_authentic_unseen_packets() {
    let g = golden();
    let keys = keys();
    let mut client = Channel::new(&keys.udp, true);
    let mut host = Channel::new(&keys.udp, false);
    let probe = client.seal(&[1]).unwrap();
    assert_eq!(probe, hex(&g["probe"]));
    let mut input = vec![2];
    input.extend(hex(&g["input"]));
    let packet = client.seal(&input).unwrap();
    assert_eq!(packet, hex(&g["encryptedInput"]));
    let mut corrupt = packet.clone();
    *corrupt.last_mut().unwrap() ^= 1;
    assert!(host.open(&corrupt).is_none());
    assert_eq!(host.open(&packet), Some((2, true, input)));
    assert!(host.open(&packet).is_none());
    assert_eq!(host.open(&probe), Some((1, false, vec![1])));
    let late = client.seal(&[1]).unwrap();
    client.sent += 1024;
    assert!(host.open(&client.seal(&[1]).unwrap()).is_some());
    assert!(host.open(&late).is_none());
    assert!(host.open(&[0; 1201]).is_none());
}

#[test]
fn input_orders_operations_and_preserves_state_on_invalid_data() {
    let body = hex(&golden()["input"]);
    let mut receiver = InputReceiver::default();
    let mut gap = body.clone();
    gap[3] = 4;
    assert!(receiver.receive(&gap, Some(4)).unwrap().is_empty());
    assert_eq!(receiver.done, 0);
    for end in 0..body.len() {
        assert!(receiver.receive(&body[..end], None).is_err());
        assert_eq!(receiver.done, 0);
    }
    let actions = receiver.receive(&body, Some(6)).unwrap();
    assert!(matches!(
        actions.as_slice(),
        [
            Msg::Move { dx: 1.5, dy: -2. },
            Msg::Scroll {
                dx: 3.,
                dy: -4.,
                phase: Phase::Changed,
                momentum: false
            },
            Msg::Magnify {
                delta: 0.25,
                phase: Phase::Ended
            },
        ]
    ));
    assert_eq!(receiver.done, 2);
    assert!(receiver.receive(&body, None).unwrap().is_empty());
    let movement = |first: u32, x: f64, y: f64| {
        [
            first.to_be_bytes().as_slice(),
            &[0],
            &x.to_be_bytes(),
            &y.to_be_bytes(),
        ]
        .concat()
    };
    assert!(
        receiver
            .receive(&movement(3, f64::NAN, 0.), Some(8))
            .is_err()
    );
    assert!(matches!(
        receiver
            .receive(&movement(3, 4., 5.), Some(9))
            .unwrap()
            .as_slice(),
        [Msg::Move { dx: 2.5, dy: 7. }]
    ));
    assert!(
        receiver
            .receive(&movement(3, 2., 3.), Some(8))
            .unwrap()
            .is_empty()
    );
    assert_eq!(receiver.point, [4., 5.]);
    assert_eq!(
        pointer_state(receiver.done, receiver.point, 10., 20.).len(),
        29
    );
}

#[test]
fn swift_shards_recover_two_lost_originals() {
    let g = golden();
    let shards: Vec<_> = g["shards"].as_array().unwrap().iter().map(hex).collect();
    let k = g["k"].as_u64().unwrap() as usize;
    for (index, shard) in shards.iter().enumerate().skip(k) {
        assert_eq!(fec::parity(&shards[..k], index).as_ref(), Some(shard));
    }
    let mut received = BTreeMap::new();
    for &index in &[4, 1, 3, 4] {
        received.insert(index, shards[index].clone());
    }
    assert_eq!(fec::recover(k, &received), Some(hex(&g["recovered"])));
    received.get_mut(&4).unwrap().pop();
    assert!(fec::recover(k, &received).is_none());
}

#[test]
fn shards_and_repairs_use_consistent_lengths_and_flags() {
    let mut bytes = vec![42; 80000];
    bytes[16..20].copy_from_slice(&12u32.to_be_bytes());
    bytes[20] = 3;
    let mut frame = FastFrame::new(bytes.clone(), 0.).unwrap();
    let packets = frame.packets();
    for block in 0..2 {
        let mut packets = packets.iter().filter(|p| p[6] == block);
        let first = packets.next().unwrap();
        assert_eq!(first[5], 1);
        assert_eq!(first[7], 2);
        assert_eq!(&first[11..15], &80000u32.to_be_bytes());
        assert!(
            std::iter::once(first)
                .chain(packets)
                .all(|p| p.len() <= 1135)
        );
    }
    let repairs = frame.repair(1, 2);
    assert_eq!(repairs.len(), 2);
    assert_eq!(repairs[0][5], 3);
    assert!(frame.repair(2, 1).is_empty());
    assert!(frame.repair(1, 0).is_empty());
}

#[test]
fn feedback_length_and_pacer_limits() {
    let mut body = vec![0; 53];
    body[0] = 3;
    body[52] = 1;
    assert!(Feedback::parse(&body).is_err());
    body.extend([0, 0, 0, 1, 0, 65]);
    assert!(Feedback::parse(&body).is_err());
    *body.last_mut().unwrap() = 2;
    assert_eq!(Feedback::parse(&body).unwrap().requests, [(1, 0, 2)]);

    let mut pacer = Pacer::default();
    pacer.enqueue(vec![2; 1100], Priority::Video);
    pacer.enqueue(vec![1; 29], Priority::State);
    assert_eq!(pacer.pop(0., 80000.), Some(vec![1; 29]));
    assert!(pacer.pop(0.001, 80000.).is_none());
    assert!(pacer.backlog(80000., 0.001) > 0.040);
    assert_eq!(pacer.pop(0.01, 80000.), Some(vec![2; 1100]));
}

#[test]
fn rate_increases_on_clear_path_and_probes_for_more_capacity() {
    let mut rate = Rate::default();
    let start = rate.video();
    for n in 1..=20 {
        let now = f64::from(n) * 0.04;
        rate.sent(u64::from(n), 7500, now);
        rate.ack(n, now + 0.08);
    }
    assert!(rate.video() > start);
    rate.hungry = true;
    assert_eq!(rate.padding(2.).unwrap()[0], 4);
    assert!(rate.pacing() > rate.video() as f64);
}

#[test]
fn rate_distinguishes_reordering_loss_and_persistent_queue_delay() {
    fn feed(rate: &mut Rate, n: u64, clock: u32, sent: f64, arrival: f64, mask: u8) {
        let mut received = [255; 32];
        if mask == 0 {
            received.fill(0);
        } else {
            received[0] = mask;
        }
        let feedback = Feedback {
            highest: n,
            mask: received,
            clock,
            delay: 0.,
            decoded: 0,
            refresh: false,
            requests: vec![],
        };
        rate.sent(n, 7500, sent);
        rate.feedback(&feedback, arrival);
    }

    let mut rate = Rate::default();
    for n in 1..=30 {
        let sent = n as f64 * 0.04;
        let mask = if n < 26 { 255 } else { 254 };
        feed(
            &mut rate,
            n,
            (sent * 1e6).round() as u32,
            sent,
            sent + 0.08,
            mask,
        );
    }
    let before = rate.video();
    // The last eight packets leave time for reordering and aren't marked lost yet.
    assert_eq!(rate.loss, 0.);

    for n in 31..=60 {
        let sent = n as f64 * 0.04;
        let queued = (n - 30) as f64 * 0.012;
        feed(
            &mut rate,
            n,
            ((sent + queued) * 1e6).round() as u32,
            sent,
            sent + 0.08 + queued,
            0,
        );
    }
    assert!(rate.loss > 0.2);
    assert!(rate.video() < before);
}
