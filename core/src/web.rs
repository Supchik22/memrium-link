//! The web service: the phone browser's side of the sync (bookmarks, history, tabs, sent pages). The computer asks; the
//! phone answers only while its owner has the sync switched on. What is inside a message is the browsers' business
//! (`web/core`), here it is bytes.

use crate::{
    proto::{Request, Response, WebEvent, WebRequest, WebResponse},
    wire::{read_msg, write_msg},
    Error, Result, Session, Stream,
};
use std::time::Duration;

/// The device says it is still there at least this often; much longer silence ends the watch.
pub const SILENCE: Duration = Duration::from_secs(45);

pub trait WebProvider: Send + Sync {
    /// Calls `send` with [`WebEvent::Changed`] when there is something new to exchange (once at the start too), and
    /// with [`WebEvent::Alive`] after quiet stretches, until it says false.
    fn watch(&self, send: &mut dyn FnMut(WebEvent) -> bool);
    /// Takes the computer's message and answers with its own; `None` when sync is switched off.
    fn exchange(&self, message: Vec<u8>) -> Option<Vec<u8>>;
}

pub(crate) fn serve(provider: &dyn WebProvider, request: WebRequest, stream: &mut Stream) -> Result<()> {
    match request {
        WebRequest::Watch => {
            provider.watch(&mut |event| write_msg(stream, &Response::Web(WebResponse::Event(event))).is_ok());
            Ok(())
        }
        WebRequest::Exchange(message) => {
            let answer = provider.exchange(message).map_or(WebResponse::Off, WebResponse::Exchange);
            write_msg(stream, &Response::Web(answer))
        }
    }
}

/// Follows the other device's changes until the connection ends or `on` says false.
pub fn watch(session: &Session, mut on: impl FnMut() -> bool) -> Result<()> {
    let mut stream = session.open()?;
    stream.set_timeout(Some(SILENCE));
    write_msg(&mut stream, &Request::Web(WebRequest::Watch))?;
    loop {
        match read_msg(&mut stream)? {
            Response::Web(WebResponse::Event(WebEvent::Alive)) => {}
            Response::Web(WebResponse::Event(WebEvent::Changed)) => {
                if !on() {
                    return Ok(());
                }
            }
            _ => return Err(Error::Protocol("the device does not offer a browser")),
        }
    }
}

/// One exchange; `None` when the device's sync is off.
pub fn exchange(session: &Session, message: Vec<u8>) -> Result<Option<Vec<u8>>> {
    let mut stream = session.open()?;
    stream.set_timeout(Some(Duration::from_secs(60)));
    write_msg(&mut stream, &Request::Web(WebRequest::Exchange(message)))?;
    match read_msg(&mut stream)? {
        Response::Web(WebResponse::Exchange(answer)) => Ok(Some(answer)),
        Response::Web(WebResponse::Off) => Ok(None),
        _ => Err(Error::Protocol("the device does not offer a browser")),
    }
}
