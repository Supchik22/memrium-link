//! One message on a stream: a u32 length and its postcard bytes.

use std::io::{Read, Write};

use serde::{de::DeserializeOwned, Serialize};

use crate::{Error, Result};

/// Larger messages are refused, so a faulty peer cannot make us allocate without limit.
pub const MAX_MESSAGE: usize = 8 << 20;

pub fn write_msg<T: Serialize>(w: &mut impl Write, msg: &T) -> Result<()> {
    let body = postcard::to_stdvec(msg)?;
    if body.len() > MAX_MESSAGE {
        return Err(Error::Protocol("message too large"));
    }
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    w.write_all(&out)?;
    Ok(())
}

pub fn read_msg<T: DeserializeOwned>(r: &mut impl Read) -> Result<T> {
    let mut len = [0; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_MESSAGE {
        return Err(Error::Protocol("message too large"));
    }
    let mut body = vec![0; len];
    r.read_exact(&mut body)?;
    Ok(postcard::from_bytes(&body)?)
}
