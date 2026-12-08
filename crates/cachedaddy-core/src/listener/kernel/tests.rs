use std::time::Duration;

use tokio::io::AsyncWriteExt as _;

use super::*;

/// A record of type 23 holding `body`.
fn record(body: &[u8]) -> Vec<u8> {
    let mut record = vec![23, 3, 3];
    record.extend_from_slice(&u16::try_from(body.len()).unwrap().to_be_bytes());
    record.extend_from_slice(body);
    record
}

/// Reads from `records` until nothing more comes within a moment.
async fn read_available<T: AsyncRead + Unpin>(records: &mut Records<T>) -> Vec<u8> {
    let mut seen = Vec::new();
    let mut chunk = [0u8; 7];
    while let Ok(read) =
        tokio::time::timeout(Duration::from_millis(50), records.read(&mut chunk)).await
    {
        let read = read.unwrap();
        if read == 0 {
            break;
        }
        seen.extend_from_slice(&chunk[..read]);
    }
    seen
}

#[tokio::test]
async fn bounded_it_hands_on_whole_records_and_reads_no_further() {
    let (mut client, server) = tokio::io::duplex(1 << 16);
    let first = record(b"finished");
    let second = record(b"GET / HTTP/1.1\r\n\r\n");
    client.write_all(&first).await.unwrap();
    client.write_all(&second[..9]).await.unwrap();
    let mut records = Records::new(server, true);
    // The first record whole, in small reads; nothing of the second, begun but not whole.
    assert_eq!(read_available(&mut records).await, first);
    client.write_all(&second[9..]).await.unwrap();
    let (mut server, rest) = records.finish().await.unwrap();
    assert_eq!(rest, second, "the record begun, read to its end");
    // The stream is at the next record's start.
    client.write_all(b"after").await.unwrap();
    let mut after = [0u8; 5];
    server.read_exact(&mut after).await.unwrap();
    assert_eq!(&after, b"after");
}

#[tokio::test]
async fn a_record_handed_on_in_part_is_finished_from_where_it_stopped() {
    let (mut client, server) = tokio::io::duplex(1 << 16);
    let whole = record(b"0123456789");
    client.write_all(&whole[..3]).await.unwrap();
    let mut records = Records::new(server, true);
    assert!(
        read_available(&mut records).await.is_empty(),
        "no header yet"
    );
    client.write_all(&whole[3..]).await.unwrap();
    let mut first = [0u8; 4];
    records.read_exact(&mut first).await.unwrap();
    assert_eq!(first, whole[..4]);
    let (_server, rest) = records.finish().await.unwrap();
    assert_eq!(rest, whole[4..], "only what was not handed on");
}

#[tokio::test]
async fn unbounded_it_hands_on_what_it_holds_then_reads_freely() {
    let (mut client, server) = tokio::io::duplex(1 << 16);
    let whole = record(b"abcdef");
    client.write_all(&whole[..8]).await.unwrap();
    let mut records = Records::new(server, true);
    assert_eq!(read_available(&mut records).await, Vec::<u8>::new());
    records.unbound();
    client.write_all(&whole[8..]).await.unwrap();
    client.write_all(b"more").await.unwrap();
    let mut expected = whole.clone();
    expected.extend_from_slice(b"more");
    assert_eq!(read_available(&mut records).await, expected);
}

#[tokio::test]
async fn a_record_longer_than_tls_allows_is_refused() {
    let (mut client, server) = tokio::io::duplex(1 << 16);
    client.write_all(&[22, 3, 1, 0xff, 0xff]).await.unwrap();
    let mut records = Records::new(server, true);
    let mut byte = [0u8; 1];
    let error = records.read(&mut byte).await.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
}

#[tokio::test]
async fn nothing_begun_finishes_with_nothing_and_an_early_end_is_an_error() {
    let (client, server) = tokio::io::duplex(64);
    let (_server, rest) = Records::new(server, true).finish().await.unwrap();
    assert_eq!(rest, Vec::<u8>::new());
    drop(client);

    let (mut client, server) = tokio::io::duplex(64);
    client.write_all(&[23, 3, 3, 0, 9, 1]).await.unwrap();
    drop(client);
    let mut records = Records::new(server, true);
    let mut byte = [0u8; 1];
    let error = records.read(&mut byte).await.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
}
