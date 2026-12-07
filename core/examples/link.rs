//! A two-process check of the core, until the daemon exists.
//!
//!   cargo run --example link -- serve <state dir> <listen addr> <shared dir>    prints an invite
//!   cargo run --example link -- pair <state dir> <invite>                       pairs and lists the roots
//!   cargo run --example link -- ls <state dir> <addr> /Shared                   a paired device lists a folder
//!   cargo run --example link -- get <state dir> <addr> /Shared/file > file
//!   cargo run --example link -- phone <state dir> <invite> <dir>               pairs and serves, like a phone

use std::{error::Error, io, net::TcpListener, path::Path, sync::Arc, thread, time::Duration};

use link_core::{
    fs::{serve, FsClient, LocalFs},
    proto::{DeviceKind, EntryKind, Hello},
    Connect, Endpoint, Identity, Invite, TrustStore,
};

fn endpoint(state: &str) -> link_core::Result<Endpoint> {
    let state = Path::new(state);
    Ok(Endpoint::new(
        Identity::load_or_create(&state.join("identity"))?,
        Hello::new("Link example", DeviceKind::Desktop, &["fs"]),
        TrustStore::load(&state.join("trusted"))?,
    ))
}

fn print_list(files: &FsClient, path: &str) -> link_core::Result<()> {
    let mut list = files.list(path)?;
    list.sort_by(|a, b| a.name.cmp(&b.name));
    for e in list {
        println!("{:>12}  {}{}", e.size, e.name, if e.kind == EntryKind::Dir { "/" } else { "" });
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["serve", state, listen, shared] => {
            let ep = Arc::new(endpoint(state)?);
            let listener = TcpListener::bind(listen)?;
            let addr = listener.local_addr()?.to_string();
            println!("{}", ep.invite(vec![addr], Duration::from_secs(600))?.to_uri());
            let files = Arc::new(LocalFs::new().root("Shared", shared));
            for tcp in listener.incoming() {
                let (ep, files, tcp) = (ep.clone(), files.clone(), tcp?);
                thread::spawn(move || match ep.accept_tcp(tcp) {
                    Ok(session) => {
                        eprintln!("connected: {} ({})", session.peer().hello.name, session.peer().code);
                        serve(&session, Some(files));
                    }
                    Err(e) => eprintln!("refused: {e}"),
                });
            }
        }
        ["pair", state, uri] => {
            let invite = Invite::parse(uri).ok_or("not an invite")?;
            let addr = invite.addrs.first().ok_or("the invite has no address")?;
            let session = endpoint(state)?.connect_tcp(addr.as_str(), Connect::Pair(&invite))?;
            println!("paired with {} ({})", session.peer().hello.name, session.peer().code);
            print_list(&FsClient::new(session), "/")?;
        }
        ["phone", state, uri, shared] => {
            let invite = Invite::parse(uri).ok_or("not an invite")?;
            let session = endpoint(state)?.connect_tcp(invite.addrs.last().ok_or("no address")?.as_str(), Connect::Pair(&invite))?;
            let mut files = LocalFs::new().root("Internal storage", shared);
            if std::env::var_os("LINK_WRITABLE").is_some() {
                files = files.writable();
            }
            serve(&session, Some(Arc::new(files)));
        }
        [cmd @ ("ls" | "get"), state, addr, path] => {
            let files = FsClient::new(endpoint(state)?.connect_tcp(addr, Connect::Known(None))?);
            if cmd == "ls" {
                print_list(&files, path)?;
            } else {
                files.download(path, &mut io::stdout().lock())?;
            }
        }
        _ => return Err("usage: serve <state> <addr> <dir> | pair <state> <invite> | ls|get <state> <addr> <path>".into()),
    }
    Ok(())
}
