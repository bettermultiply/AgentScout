#[path = "ascout-fs-holder/namespace.rs"]
mod namespace;
#[path = "ascout-fs-holder/protocol.rs"]
mod protocol;

use std::{io, path::PathBuf};

fn main() -> io::Result<()> {
    if let Some(socket) = std::env::args_os().nth(1) {
        if socket == "--overlay" {
            ascout::runtime::backends::filesystem::overlay_mount::run()
        } else {
            protocol::serve(protocol::listen(&PathBuf::from(socket))?)
        }
    } else {
        namespace::run()
    }
}
