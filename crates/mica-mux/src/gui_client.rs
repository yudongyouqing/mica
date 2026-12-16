//! Client handle for the internal binary `mica-app` <-> `mica-mux` GUI channel (#194).
//!
//! Spawns a dedicated background reader thread so high-frequency `PaneOutput` binary frames
//! flow into an mpsc channel (and optionally trigger a wake callback, e.g. `PostMessageW`)
//! while keyboard/resize/detach frames can be written concurrently without blocking.

use std::io::{self, BufReader};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use crate::gui_proto::{GuiToMux, MuxToGui, read_mux_to_gui, write_gui_to_mux};
use crate::transport::{self, ConnWriter};

#[derive(Clone)]
pub struct GuiSender {
    writer: Arc<Mutex<ConnWriter>>,
}

impl GuiSender {
    pub fn send(&self, msg: &GuiToMux) -> io::Result<()> {
        let mut guard = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        write_gui_to_mux(&mut *guard, msg)
    }
}

pub struct GuiClient {
    writer: Arc<Mutex<ConnWriter>>,
    rx: mpsc::Receiver<MuxToGui>,
    window_id: u64,
}

impl Drop for GuiClient {
    fn drop(&mut self) {
        if let Ok(guard) = self.writer.lock() {
            transport::shutdown_writer(&guard);
        }
    }
}

impl GuiClient {
    /// Connect to `gui_endpoint`, send `GuiToMux::Hello`, and start receiving `MuxToGui` frames.
    /// Optional `on_frame_wake` is called whenever a frame arrives (e.g., to post `WM_APP_MUX`
    /// to a Win32 HWND without introducing any Win32 dependency into `mica-mux`).
    /// `create_window = true` (Phase C) requests a dedicated fresh window slot on
    /// the daemon instead of attaching every existing pane.
    pub fn connect(
        gui_endpoint: &str,
        window_id: u64,
        focus_pane_id: Option<u64>,
        create_window: bool,
        on_frame_wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> io::Result<Self> {
        let (reader, mut writer) = transport::connect(gui_endpoint)?;
        write_gui_to_mux(
            &mut writer,
            &GuiToMux::Hello {
                window_id,
                focus_pane_id,
                create_window,
            },
        )?;
        let writer = Arc::new(Mutex::new(writer));
        let (tx, rx) = mpsc::channel::<MuxToGui>();

        std::thread::Builder::new()
            .name(format!("mica-mux-gui-r-{window_id}"))
            .spawn(move || {
                let mut br = BufReader::new(reader);
                while let Ok(Some(msg)) = read_mux_to_gui(&mut br) {
                    if tx.send(msg).is_err() {
                        break;
                    }
                    if let Some(ref wake) = on_frame_wake {
                        wake();
                    }
                }
            })?;

        Ok(Self {
            writer,
            rx,
            window_id,
        })
    }

    /// The window id this client registered with (`GuiToMux::Hello`).
    pub fn window_id(&self) -> u64 {
        self.window_id
    }

    /// Return a `Clone + Send + Sync` handle for sending frames from worker threads.
    pub fn sender(&self) -> GuiSender {
        GuiSender {
            writer: Arc::clone(&self.writer),
        }
    }

    pub fn send(&self, msg: &GuiToMux) -> io::Result<()> {
        let mut guard = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        write_gui_to_mux(&mut *guard, msg)
    }

    /// Graceful Mode 2 detach (window `×`): notifies daemon and shuts down socket cleanly.
    pub fn detach(&self) {
        let _ = self.send(&GuiToMux::Detach {
            window_id: self.window_id,
        });
        if let Ok(guard) = self.writer.lock() {
            transport::shutdown_writer(&guard);
        }
    }

    /// Non-blocking receive of the next incoming `MuxToGui` frame.
    pub fn try_recv(&self) -> Result<MuxToGui, mpsc::TryRecvError> {
        self.rx.try_recv()
    }

    /// Blocking receive with timeout (useful during initial snapshot handshake & tests).
    pub fn recv_timeout(&self, timeout: Duration) -> Result<MuxToGui, mpsc::RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }
}
