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
}

impl RuntimeProxy {
    pub fn serve(&self, stream: Stream) -> io::Result<()> {
        stream.prepare()?;
        let mut reader = stream.try_clone()?;
        let (out, out_rx) = mpsc::channel::<AdapterMessage>();
        let id = self.runtime.open_session(out.clone());
        let commands = match commands::Commands::start(self.runtime.clone(), Some(id)) {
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
                Ok(Some(ControlMessage::Request(request))) => shared.dispatch(request),
                Ok(None) => break Ok(()),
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
