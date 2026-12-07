//! The notices service: calls and messages as the device's notifications show them. The watcher opens a stream and
//! events come down it for as long as it lives; pressing a notice's button is a request of its own.

use crate::{
    proto::{NoticeEvent, NoticeRequest, Request, Response},
    wire::{read_msg, write_msg},
    Error, Result, Session, Stream,
};
use std::time::Duration;

/// The device says it is still there at least this often; much longer silence ends the watch.
pub const SILENCE: Duration = Duration::from_secs(30);

pub trait NoticeProvider: Send + Sync {
    /// Hands events to `send` as they happen, [`NoticeEvent::Alive`] every few quiet seconds, until it says false.
    fn watch(&self, send: &mut dyn FnMut(NoticeEvent) -> bool);
    /// Presses a button of a notice that is still shown.
    fn press(&self, key: &str, action: u16) -> bool;
}

pub(crate) fn serve(provider: &dyn NoticeProvider, request: NoticeRequest, stream: &mut Stream) -> Result<()> {
    match request {
        NoticeRequest::Watch => {
            provider.watch(&mut |event| write_msg(stream, &Response::Notice(event)).is_ok());
            Ok(())
        }
        NoticeRequest::Press { key, action } => write_msg(stream, &Response::Pressed(provider.press(&key, action))),
    }
}

/// Follows the other device's notices until the connection ends.
pub fn watch(session: &Session, mut on: impl FnMut(NoticeEvent)) -> Result<()> {
    let mut stream = session.open()?;
    stream.set_timeout(Some(SILENCE));
    write_msg(&mut stream, &Request::Notices(NoticeRequest::Watch))?;
    loop {
        match read_msg(&mut stream)? {
            Response::Notice(NoticeEvent::Alive) => {}
            Response::Notice(event) => on(event),
            _ => return Err(Error::Protocol("the device does not share its notifications")),
        }
    }
}

pub fn press(session: &Session, key: &str, action: u16) -> Result<bool> {
    let mut stream = session.open()?;
    stream.set_timeout(Some(Duration::from_secs(15)));
    write_msg(&mut stream, &Request::Notices(NoticeRequest::Press { key: key.into(), action }))?;
    match read_msg(&mut stream)? {
        Response::Pressed(done) => Ok(done),
        _ => Err(Error::Protocol("unexpected answer")),
    }
}
