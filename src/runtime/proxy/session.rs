use super::*;
use crate::protocol::contract::*;
use crate::protocol::endpoint::Stream;
use crate::protocol::transport;
use std::io;
use std::sync::mpsc;
use std::thread;

pub struct RuntimeProxy {
    pub adapter_instance: String,
    pub registry: Arc<crate::runtime::backend_registry::BackendRegistry>,
    pub runtime: Arc<BaseRuntime>,
    pub caller_identity: Option<(u32, u32)>,
}

impl RuntimeProxy {
    pub fn serve(&self, stream: Stream) -> io::Result<()> {
        if let Some(identity) = self.caller_identity {
            use std::os::unix::fs::MetadataExt;
            let peer = stream.unix_credentials()?;
            if peer.pid == 0 {
                // The connecting process disappeared before accept.
                return Ok(());
            }
            let peer_namespace = match std::fs::metadata(format!("/proc/{}/ns/mnt", peer.pid)) {
                Ok(namespace) => namespace,
                // A short-lived probe can exit before its namespace is inspected.
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error),
            };
            let runtime_namespace = std::fs::metadata("/proc/self/ns/mnt")?;
            if (peer.uid, peer.gid) != identity || peer_namespace.ino() != runtime_namespace.ino() {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "untrusted runtime control peer"));
            }
        }
        stream.prepare()?;
        let mut reader = stream.try_clone()?;
        let (out, out_rx) = mpsc::channel::<AdapterMessage>();
        let id = self.runtime.open_session(out.clone());
        let commands = match commands::Commands::start(self.runtime.clone(), Some(id), self.caller_identity) {
            Ok(commands) => commands,
            Err(error) => {
                let _ = self.runtime.close_session(id);
                return Err(error);
            }
        };
        let mut writer = stream;
        let write = thread::spawn(move || {
            for message in out_rx {
                if transport::write_message(&mut writer, &message).is_err() {
                    let _ = writer.shutdown(std::net::Shutdown::Both);
                    break;
                }
            }
        });

        let _ = out.send(AdapterMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            adapter_instance: self.adapter_instance.clone(),
            capabilities: self.runtime.capabilities(),
            backend_ids: self.runtime.backend_ids(),
        });

        let shared = Arc::new(Shared {
            session_id: Some(id),
            commands: Some(commands),
            runtime: self.runtime.clone(),
            out,
            queues: Mutex::default(),
            seen: Mutex::default(),
            known: Mutex::default(),
        });
        let watcher = shared.clone().start_state_watcher();
        let result = loop {
            match transport::read_message::<_, ControlMessage>(&mut reader) {
                Ok(Some(ControlMessage::Request(mut request))) => {
                    if let Some((uid, gid)) = self.caller_identity {
                        let launch = match &mut request.operation {
                            Operation::LaunchAgent { agent } => Some(agent),
                            Operation::BranchEnvironment { agent, .. } => agent.as_mut(),
                            _ => None,
                        };
                        if let Some(launch) = launch {
                            launch.uid = Some(uid);
                            launch.gid = Some(gid);
                        }
                    }
                    shared.dispatch(request);
                }
                Ok(None) => break Ok(()),
                Err(error) if error.kind() == io::ErrorKind::ConnectionReset => break Ok(()),
                Err(error) => break Err(error),
            }
        };
        let _ = reader.shutdown(std::net::Shutdown::Both);
        let queues: Vec<_> = shared.queues.lock().unwrap().values().cloned().collect();
        for queue in &queues {
            queue.close();
        }
        if let Some(commands) = &shared.commands {
            commands.stop();
        }
        for queue in &queues {
            queue.join();
        }
        let cleanup = self.runtime.close_session(id).map_err(io::Error::other);
        if let Some(commands) = &shared.commands {
            commands.join();
        }
        drop(shared);
        let _ = watcher.join();
        let _ = write.join();
        cleanup.and(result)
    }
}
