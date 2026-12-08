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
async fn it_reads_freely_and_finishes_the_record_begun() {
    let (mut client, server) = tokio::io::duplex(1 << 16);
    let first = record(b"finished");
    let second = record(b"GET / HTTP/1.1\r\n\r\n");
    client.write_all(&first).await.unwrap();
    client.write_all(&second[..9]).await.unwrap();
    let mut records = Records::new(server);
    let mut read = first.clone();
    read.extend_from_slice(&second[..9]);
    assert_eq!(read_available(&mut records).await, read);
    client.write_all(&second[9..]).await.unwrap();
    client.write_all(b"after").await.unwrap();
    let (mut server, rest) = records.finish().await.unwrap();
    assert_eq!(rest, second[9..], "the record begun, read to its end");
    // The stream is at the next record's start.
    let mut after = [0u8; 5];
    server.read_exact(&mut after).await.unwrap();
    assert_eq!(&after, b"after");
}

#[tokio::test]
async fn a_record_begun_in_its_header_is_finished_whole() {
    let (mut client, server) = tokio::io::duplex(1 << 16);
    let whole = record(b"0123456789");
    client.write_all(&whole[..3]).await.unwrap();
    let mut records = Records::new(server);
    assert_eq!(read_available(&mut records).await, whole[..3]);
    client.write_all(&whole[3..]).await.unwrap();
    client.write_all(&record(b"next")).await.unwrap();
    let (_server, rest) = records.finish().await.unwrap();
    assert_eq!(rest, whole[3..], "the header's rest, then the payload");
}

#[tokio::test]
async fn at_a_records_end_it_finishes_with_nothing() {
    let (mut client, server) = tokio::io::duplex(1 << 16);
    let whole = record(b"");
    client.write_all(&whole).await.unwrap();
    client.write_all(&record(b"abc")).await.unwrap();
    let mut records = Records::new(server);
    let mut header = [0u8; HEADER];
    records.read_exact(&mut header).await.unwrap();
    let (_server, rest) = records.finish().await.unwrap();
    assert_eq!(rest, Vec::<u8>::new(), "an empty record ends at its header");
}

#[tokio::test]
async fn a_record_longer_than_tls_allows_is_refused() {
    let (mut client, server) = tokio::io::duplex(1 << 16);
    client.write_all(&[22, 3, 1, 0xff, 0xff]).await.unwrap();
    let mut records = Records::new(server);
    let mut header = [0u8; HEADER];
    let error = records.read_exact(&mut header).await.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
}

#[tokio::test]
async fn an_end_before_the_record_does_is_an_error() {
    let (mut client, server) = tokio::io::duplex(64);
    client.write_all(&[23, 3, 3, 0, 9, 1]).await.unwrap();
    drop(client);
    let mut records = Records::new(server);
    let mut read = [0u8; 6];
    records.read_exact(&mut read).await.unwrap();
    let error = records.finish().await.map(drop).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
}
