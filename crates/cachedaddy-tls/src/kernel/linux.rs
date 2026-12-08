//! The system calls of kernel TLS on Linux, through nix and socket2 (no unsafe code here).

use std::io::{self, IoSlice, IoSliceMut};
use std::net::{Ipv4Addr, Ipv6Addr, TcpListener, TcpStream};
use std::os::fd::{AsFd, AsRawFd};

use nix::errno::Errno;
use nix::libc;
use nix::sys::socket::sockopt::{TcpTlsRx, TcpTlsTx, TcpUlp, TlsCryptoInfo};
use nix::sys::socket::{ControlMessageOwned, MsgFlags, setsockopt};
use rustls::ConnectionTrafficSecrets;

use super::{CLOSE_NOTIFY, Cipher, Received, Support, classify, record_type_control};

/// Probes the kernel on loopback connections of its own: the `tls` upper layer protocol, then
/// each cipher both ways (a socket takes its keys once, so one connection per cipher).
pub(super) fn probe() -> Support {
    let mut ciphers = [false; 3];
    for cipher in Cipher::ALL {
        let (_client, server) = match pair() {
            Ok(pair) => pair,
            Err(error) => {
                return Support::unavailable(format!(
                    "cannot probe it on a loopback connection: {error}"
                ));
            }
        };
        if let Err(error) = setsockopt(&server, TcpUlp::default(), b"tls") {
            return Support::unavailable(match error {
                Errno::ENOENT => "the kernel's `tls` module is not loaded (`modprobe tls`; a \
                                 process without CAP_NET_ADMIN cannot load it itself)"
                    .to_owned(),
                error => format!("the kernel refuses the `tls` upper layer protocol: {error}"),
            });
        }
        let info = match probe_info(cipher) {
            Ok(info) => info,
            Err(error) => return Support::unavailable(error.to_string()),
        };
        ciphers[cipher as usize] = setsockopt(&server, TcpTlsTx, &info).is_ok()
            && setsockopt(&server, TcpTlsRx, &info).is_ok();
    }
    Support {
        unavailable: None,
        ciphers,
    }
}

/// A connected pair on loopback (IPv4, else IPv6).
fn pair() -> io::Result<(TcpStream, TcpStream)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .or_else(|_| TcpListener::bind((Ipv6Addr::LOCALHOST, 0)))?;
    let client = TcpStream::connect(listener.local_addr()?)?;
    let (server, _) = listener.accept()?;
    Ok((client, server))
}

/// `cipher`'s parameters with a random key and IV, for the probe (which sends no record).
fn probe_info(cipher: Cipher) -> io::Result<TlsCryptoInfo> {
    let random = rustls::crypto::aws_lc_rs::default_provider().secure_random;
    let mut key = [0; 32];
    let mut iv = [0; 12];
    random
        .fill(&mut key)
        .and_then(|()| random.fill(&mut iv))
        .map_err(|_| io::Error::other("no random bytes for the kernel TLS probe"))?;
    Ok(crypto_info(cipher, &key, &iv, 0))
}

/// The cipher and parameters of `secrets`, the next record's sequence number `seq`.
fn secrets_info(seq: u64, secrets: &ConnectionTrafficSecrets) -> io::Result<TlsCryptoInfo> {
    let (cipher, key, iv) = match secrets {
        ConnectionTrafficSecrets::Aes128Gcm { key, iv } => (Cipher::Aes128Gcm, key, iv),
        ConnectionTrafficSecrets::Aes256Gcm { key, iv } => (Cipher::Aes256Gcm, key, iv),
        ConnectionTrafficSecrets::Chacha20Poly1305 { key, iv } => {
            (Cipher::Chacha20Poly1305, key, iv)
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "a cipher kernel TLS does not take",
            ));
        }
    };
    let iv: &[u8; 12] = iv
        .as_ref()
        .try_into()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "a TLS 1.3 IV is 12 bytes"))?;
    Ok(crypto_info(cipher, key.as_ref(), iv, seq))
}

/// The kernel's parameters for TLS 1.3 records with `cipher` under `key` (its first bytes, as
/// many as the cipher's key has) and `iv`, the next record's sequence number `seq`. TLS 1.3's
/// 12-byte IV is the kernel's 4-byte salt and 8-byte IV for AES-GCM, and its IV alone for
/// ChaCha20-Poly1305.
fn crypto_info(cipher: Cipher, key: &[u8], iv: &[u8; 12], seq: u64) -> TlsCryptoInfo {
    let rec_seq = seq.to_be_bytes();
    let info = |cipher_type| libc::tls_crypto_info {
        version: libc::TLS_1_3_VERSION,
        cipher_type,
    };
    let mut salt = [0; 4];
    salt.copy_from_slice(&iv[..4]);
    let mut explicit = [0; 8];
    explicit.copy_from_slice(&iv[4..]);
    match cipher {
        Cipher::Aes128Gcm => {
            let mut k = [0; 16];
            k.copy_from_slice(&key[..16]);
            TlsCryptoInfo::Aes128Gcm(libc::tls12_crypto_info_aes_gcm_128 {
                info: info(libc::TLS_CIPHER_AES_GCM_128),
                iv: explicit,
                key: k,
                salt,
                rec_seq,
            })
        }
        Cipher::Aes256Gcm => {
            let mut k = [0; 32];
            k.copy_from_slice(&key[..32]);
            TlsCryptoInfo::Aes256Gcm(libc::tls12_crypto_info_aes_gcm_256 {
                info: info(libc::TLS_CIPHER_AES_GCM_256),
                iv: explicit,
                key: k,
                salt,
                rec_seq,
            })
        }
        Cipher::Chacha20Poly1305 => {
            let mut k = [0; 32];
            k.copy_from_slice(&key[..32]);
            TlsCryptoInfo::Chacha20Poly1305(libc::tls12_crypto_info_chacha20_poly1305 {
                info: info(libc::TLS_CIPHER_CHACHA20_POLY1305),
                iv: *iv,
                key: k,
                salt: [],
                rec_seq,
            })
        }
    }
}

/// Moves `connection` (its handshake done, nothing left to send, nothing read past the last
/// whole record but what its reader holds, already taken) into the kernel on `socket`: the
/// records it sent and received under the keys that move, each way.
///
/// # Errors
///
/// rustls's, if it will not give the secrets, or the kernel's, if it will not take them; either
/// way the connection is spent and must be closed.
pub fn install(socket: &impl AsFd, connection: rustls::ServerConnection) -> io::Result<(u64, u64)> {
    let secrets = connection
        .dangerous_extract_secrets()
        .map_err(io::Error::other)?;
    let (tx_seq, tx) = &secrets.tx;
    let (rx_seq, rx) = &secrets.rx;
    setsockopt(socket, TcpUlp::default(), b"tls")?;
    setsockopt(socket, TcpTlsTx, &secrets_info(*tx_seq, tx)?)?;
    setsockopt(socket, TcpTlsRx, &secrets_info(*rx_seq, rx)?)?;
    Ok((*tx_seq, *rx_seq))
}

/// Reads what the kernel decrypted on `socket` into `buf`, without waiting (`EAGAIN` is
/// `WouldBlock`). A record other than application data comes alone, its content in `buf`.
///
/// # Errors
///
/// The socket's, such as a record that fails to decrypt (`EBADMSG`).
pub fn receive(socket: &impl AsRawFd, buf: &mut [u8]) -> io::Result<Received> {
    // `CMSG_SPACE(1)` with room to spare.
    let mut control = [0u8; 64];
    let (bytes, kind) = {
        let mut iov = [IoSliceMut::new(buf)];
        let message = nix::sys::socket::recvmsg::<()>(
            socket.as_raw_fd(),
            &mut iov,
            Some(&mut control),
            MsgFlags::MSG_DONTWAIT,
        )?;
        let mut kind = super::APPLICATION_DATA;
        for cmsg in message.cmsgs()? {
            if let ControlMessageOwned::TlsGetRecordType(t) = cmsg {
                kind = record_type(t);
            }
        }
        (message.bytes, kind)
    };
    Ok(classify(kind, &buf[..bytes], bytes))
}

fn record_type(t: nix::sys::socket::TlsGetRecordType) -> u8 {
    use nix::sys::socket::TlsGetRecordType as T;
    match t {
        T::ChangeCipherSpec => 20,
        T::Alert => super::ALERT,
        T::Handshake => super::HANDSHAKE,
        T::ApplicationData => super::APPLICATION_DATA,
        T::Unknown(other) => other,
        _ => 0,
    }
}

/// Sends `close_notify` on `socket`, without waiting (`WouldBlock` if it has no room).
///
/// # Errors
///
/// The socket's.
pub fn send_close_notify(socket: &impl AsFd) -> io::Result<()> {
    let control = record_type_control(super::ALERT);
    let payload = [IoSlice::new(&CLOSE_NOTIFY)];
    let message = socket2::MsgHdr::new()
        .with_buffers(&payload)
        .with_control(&control);
    let sent = socket2::SockRef::from(socket)
        .sendmsg(&message, libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT)?;
    if sent == CLOSE_NOTIFY.len() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "close_notify was not sent whole",
        ))
    }
}
