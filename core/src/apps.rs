//! The programs service: which programs the device can start, and their icons.

use crate::{
    proto::{App, AppsRequest, AppsResponse, Request, Response},
    wire::{read_msg, write_msg},
    Error, Result, Session,
};
use std::time::Duration;

/// A larger icon is refused.
const MAX_ICON: usize = 1 << 20;

pub trait AppsProvider: Send + Sync {
    fn list(&self) -> Vec<App>;
    fn icon(&self, package: &str) -> Option<Vec<u8>>;
}

/// Is this a name Android allows for a package? (The other side's word goes into file names and command lines.)
pub fn is_package(name: &str) -> bool {
    !name.is_empty() && name.len() <= 200 && !name.starts_with('.') && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
}

pub(crate) fn answer(provider: &dyn AppsProvider, request: AppsRequest) -> AppsResponse {
    match request {
        AppsRequest::List => AppsResponse::List(provider.list()),
        AppsRequest::Icon { package } => match provider.icon(&package).filter(|i| i.len() <= MAX_ICON) {
            Some(png) if is_package(&package) => AppsResponse::Icon(png),
            _ => AppsResponse::Missing,
        },
    }
}

fn call(session: &Session, request: AppsRequest) -> Result<AppsResponse> {
    let mut stream = session.open()?;
    stream.set_timeout(Some(Duration::from_secs(30)));
    write_msg(&mut stream, &Request::Apps(request))?;
    match read_msg(&mut stream)? {
        Response::Apps(r) => Ok(r),
        _ => Err(Error::Protocol("the device does not offer its programs")),
    }
}

/// The other device's programs; entries with names that are not package names are dropped.
pub fn list(session: &Session) -> Result<Vec<App>> {
    match call(session, AppsRequest::List)? {
        AppsResponse::List(mut l) => {
            l.retain(|a| is_package(&a.package));
            Ok(l)
        }
        _ => Err(Error::Protocol("unexpected answer")),
    }
}

pub fn icon(session: &Session, package: &str) -> Result<Option<Vec<u8>>> {
    match call(session, AppsRequest::Icon { package: package.into() })? {
        AppsResponse::Icon(png) => Ok(Some(png)),
        AppsResponse::Missing => Ok(None),
        _ => Err(Error::Protocol("unexpected answer")),
    }
}
