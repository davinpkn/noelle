#![no_main]

use libfuzzer_sys::fuzz_target;
use noelle_tds::packet::{PacketHeader, PacketType, frame_message};

fuzz_target!(|data: &[u8]| {
    // A header parser must never panic, whatever the bytes claim.
    if let Ok(raw) = <[u8; 8]>::try_from(&data[..data.len().min(8)]) {
        let _ = PacketHeader::parse(raw);
    }

    // Framing must be total for every payload and every legal packet size.
    let payload = data.get(8..).unwrap_or_default();
    let packet_size = data
        .first()
        .map_or(4096, |byte| 512 + u16::from(*byte) * 4);
    let framed = frame_message(PacketType::Reply, payload, packet_size, 0, 1);

    // Reassembling what we just framed must return the original payload.
    let mut cursor = 0;
    let mut decoded = Vec::new();
    while cursor + 8 <= framed.len() {
        let header = PacketHeader::parse(
            framed[cursor..cursor + 8]
                .try_into()
                .expect("slice is exactly eight bytes"),
        )
        .expect("framed headers are valid");
        let body = usize::from(header.length) - 8;
        decoded.extend_from_slice(&framed[cursor + 8..cursor + 8 + body]);
        cursor += usize::from(header.length);
    }
    assert_eq!(decoded, payload);
});
