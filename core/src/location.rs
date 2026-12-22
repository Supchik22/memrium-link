//! The location service: where the device is (a phone's GPS). The computer asks to watch; the phone sends a fix when it
//! has a new one and says it is still there after quiet stretches, and answers `Off` while its owner's switch is off.
//! Nothing is ever sent unasked, and nothing is kept here.

use crate::{
    proto::{LocationEvent, Report, LocationRequest, LocationResponse, Request, Response},
    wire::{read_msg, write_msg},
    Error, Result, Session,
};
use std::time::Duration;

/// The device says something at least this often; much longer silence ends the watch.
pub const SILENCE: Duration = Duration::from_secs(45);

pub trait LocationProvider: Send + Sync {
    /// Calls `send` with each new fix and with `Alive` in quiet stretches, until it says false. Returns false at once
    /// when the owner has the sharing switched off.
    fn watch(&self, send: &mut dyn FnMut(LocationEvent) -> bool) -> bool;
}

pub(crate) fn serve(provider: &dyn LocationProvider, request: LocationRequest, stream: &mut crate::Stream) -> Result<()> {
    match request {
        LocationRequest::Watch => {
            let on = provider.watch(&mut |event| write_msg(stream, &Response::Location(LocationResponse::Event(event))).is_ok());
            if on {
                Ok(())
            } else {
                write_msg(stream, &Response::Location(LocationResponse::Off))
            }
        }
    }
}

/// Follows the device's position until the connection ends or `on` says false. `Ok(false)`: the device has it off.
/// A device that sends a bare fix (older) is read as a report with only that fix, as if from the satellites.
pub fn watch(session: &Session, mut on: impl FnMut(Report) -> bool) -> Result<bool> {
    let mut stream = session.open()?;
    stream.set_timeout(Some(SILENCE));
    write_msg(&mut stream, &Request::Location(LocationRequest::Watch))?;
    loop {
        match read_msg(&mut stream)? {
            Response::Location(LocationResponse::Event(LocationEvent::Alive)) => {}
            Response::Location(LocationResponse::Event(LocationEvent::Fix(f))) => {
                if !on(Report { gnss: Some(f), network: None, sky: None, skew: None }) {
                    return Ok(true);
                }
            }
            Response::Location(LocationResponse::Event(LocationEvent::Report(r))) => {
                if !on(r) {
                    return Ok(true);
                }
            }
            Response::Location(LocationResponse::Off) => return Ok(false),
            _ => return Err(Error::Protocol("the device does not share its location")),
        }
    }
}
