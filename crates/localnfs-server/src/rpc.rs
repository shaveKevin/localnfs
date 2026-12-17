//! ONC RPC v2 framing and authentication (RFC 5531). AUTH_SYS is an
//! assertion, not a password. It is accepted only on a local transport.
use crate::xdr::{XdrError, XdrReader, XdrWriter};
use bytes::BufMut;
use std::io;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const RPC_VERSION: u32 = 2;
pub const NFS_PROGRAM: u32 = 100003;
pub const NFS_V4: u32 = 4;
pub const MSG_CALL: u32 = 0;
pub const MSG_REPLY: u32 = 1;
pub const REPLY_ACCEPTED: u32 = 0;
pub const ACCEPT_SUCCESS: u32 = 0;
pub const ACCEPT_PROG_UNAVAIL: u32 = 1;
pub const ACCEPT_PROG_MISMATCH: u32 = 2;
pub const ACCEPT_PROC_UNAVAIL: u32 = 3;
pub const ACCEPT_GARBAGE_ARGS: u32 = 4;

pub const MAX_RECORD: usize = 4 * 1024 * 1024;
const MAX_FRAGMENTS: usize = 256;
const MAX_AUTH: usize = 400;

#[derive(Debug)]
pub struct RpcCallHeader {
    pub xid: u32,
    pub prog: u32,
    pub vers: u32,
    pub proc_num: u32,
    pub uid: Option<u32>,
}

fn auth_sys(body: &[u8]) -> Result<u32, XdrError> {
    let mut auth = XdrReader::new(body);
    let _stamp = auth.read_u32()?;
    let host = auth.read_opaque()?;
    if host.len() > 255 {
        return Err(XdrError::LengthTooLarge(host.len()));
    }
    let uid = auth.read_u32()?;
    let _gid = auth.read_u32()?;
    let groups = auth.read_u32()? as usize;
    if groups > 16 || auth.remaining() != groups * 4 {
        return Err(XdrError::LengthTooLarge(groups));
    }
    Ok(uid)
}

pub(crate) enum CallError {
    Invalid(XdrError),
    Version(u32),
    Auth(u32, u32, XdrError),
}

impl From<XdrError> for CallError {
    fn from(e: XdrError) -> Self {
        Self::Invalid(e)
    }
}

impl CallError {
    pub(crate) fn reject(self, w: &mut XdrWriter) -> io::Result<()> {
        match self {
            Self::Invalid(e) => return Err(io::Error::new(io::ErrorKind::InvalidData, e)),
            Self::Version(xid) => {
                // MSG_DENIED / RPC_MISMATCH / low / high
                for word in [xid, MSG_REPLY, 1, 0, RPC_VERSION, RPC_VERSION] {
                    w.write_u32(word);
                }
            }
            Self::Auth(xid, reason, _) => auth_error(w, xid, reason),
        }
        Ok(())
    }
}

fn read_auth<'a>(r: &mut XdrReader<'a>) -> Result<(u32, &'a [u8]), XdrError> {
    let flavor = r.read_u32()?;
    let body = r.read_opaque()?;
    if body.len() > MAX_AUTH {
        return Err(XdrError::LengthTooLarge(body.len()));
    }
    Ok((flavor, body))
}

pub fn parse_rpc_call(r: &mut XdrReader<'_>) -> Result<RpcCallHeader, XdrError> {
    decode_rpc_call(r).map_err(|e| match e {
        CallError::Invalid(e) | CallError::Auth(_, _, e) => e,
        CallError::Version(_) => XdrError::UnexpectedEof,
    })
}

pub(crate) fn decode_rpc_call(r: &mut XdrReader<'_>) -> Result<RpcCallHeader, CallError> {
    let xid = r.read_u32()?;
    if r.read_u32()? != MSG_CALL {
        return Err(CallError::Invalid(XdrError::UnexpectedEof));
    }
    if r.read_u32()? != RPC_VERSION {
        return Err(CallError::Version(xid));
    }
    let prog = r.read_u32()?;
    let vers = r.read_u32()?;
    let proc_num = r.read_u32()?;
    // RFC 5531 AUTH_BADCRED and AUTH_BADVERF. The record is complete,
    // so the next call on this connection can still be decoded safely.
    let bad_cred = |e| CallError::Auth(xid, 1, e);
    let bad_verf = |e| CallError::Auth(xid, 3, e);
    let (flavor, cred) = read_auth(r).map_err(bad_cred)?;
    let (verifier, verf) = read_auth(r).map_err(bad_verf)?;
    let uid = if flavor == 1 {
        let uid = auth_sys(cred).map_err(bad_cred)?;
        if verifier != 0 || !verf.is_empty() {
            return Err(bad_verf(XdrError::UnexpectedEof));
        }
        Some(uid)
    } else {
        None
    };
    Ok(RpcCallHeader {
        xid,
        prog,
        vers,
        proc_num,
        uid,
    })
}

pub fn write_auth_denied(w: &mut XdrWriter, xid: u32) {
    auth_error(w, xid, 5); // AUTH_TOOWEAK
}

fn auth_error(w: &mut XdrWriter, xid: u32, reason: u32) {
    for word in [xid, MSG_REPLY, 1, 1, reason] {
        w.write_u32(word);
    }
}

pub fn write_rpc_reply_header(w: &mut XdrWriter, xid: u32, accept_stat: u32) {
    for word in [xid, MSG_REPLY, REPLY_ACCEPTED, 0, 0, accept_stat] {
        w.write_u32(word);
    }
}

pub async fn read_rpc_record<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut msg = Vec::new();
    for fragment in 0..MAX_FRAGMENTS {
        let mut hdr = [0u8; 4];
        if reader.read(&mut hdr[..1]).await? == 0 {
            if fragment == 0 {
                return Ok(None);
            }
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        reader.read_exact(&mut hdr[1..]).await?;
        let val = u32::from_be_bytes(hdr);
        let len = (val & 0x7fff_ffff) as usize;
        if len > MAX_RECORD - msg.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "RPC record too large",
            ));
        }
        let start = msg.len();
        if start + len > msg.capacity() {
            let capacity = (2 * msg.capacity()).clamp(start + len, MAX_RECORD);
            msg.try_reserve_exact(capacity - start)
                .map_err(|_| io::ErrorKind::OutOfMemory)?;
        }
        // Fill the reserved capacity directly. Zeroing a 1 MiB WRITE first
        // would touch every byte once more.
        let end = start + len;
        while msg.len() < end {
            let remaining = end - msg.len();
            if reader.read_buf(&mut (&mut msg).limit(remaining)).await? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
        if val >> 31 != 0 {
            return Ok(Some(msg));
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "too many RPC fragments",
    ))
}

pub async fn write_rpc_record<W: AsyncWrite + Unpin>(
    writer: &mut W,
    payload: &[u8],
) -> io::Result<()> {
    if payload.len() > 16 * 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "RPC reply too large",
        ));
    }
    let marker = (0x8000_0000u32 | payload.len() as u32).to_be_bytes();
    // Avoid allocating a second copy of an entire READ reply for framing.
    let mut slices = [io::IoSlice::new(&marker), io::IoSlice::new(payload)];
    let mut pending = &mut slices[..];
    while !pending.is_empty() {
        let n = writer.write_vectored(pending).await?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        io::IoSlice::advance_slices(&mut pending, n);
    }
    writer.flush().await
}
