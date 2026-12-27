//! A guest that stands still where its memory was taken, so that what the host has for it can be
//! kept with that, and go on in another process.

use super::*;
use crate::fs9p::SavedMount;
use crate::vsock::{SavedVsock, VsockStream};
use serde::Deserialize;

/// The host's side of what a guest is connected with.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Links {
    vsock: SavedVsock,
    mounts: Vec<SavedMount>,
    kept: (u32, u32),
    /// More of them, after that one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    more: Vec<(u32, u32)>,
}

impl Links {
    pub(super) fn restore(
        &self,
        vsock: &Arc<VsockHost>,
        p9: &Arc<P9Server>,
        mounts: &[MountSpec],
    ) -> Result<Vec<VsockStream>> {
        let mut kept = Vec::new();
        for stream in vsock.restore(&self.vsock).context("saved connections")? {
            let ports = stream.ports();
            let mount = self
                .mounts
                .iter()
                .find(|m| ports == (crate::fs9p::P9_VSOCK_PORT, m.port));
            if let Some(mount) = mount {
                let Some(spec) = mounts.iter().find(|m| m.guest_path == mount.guest_path) else {
                    bail!("no folder for {}", mount.guest_path);
                };
                p9.restore(stream, mount, &spec.host_path, spec.read_only)?;
            } else if let Some(place) = self.place(ports) {
                kept.push((place, stream));
            }
        }
        kept.sort_by_key(|(place, _)| *place);
        Ok(kept.into_iter().map(|(_, stream)| stream).collect())
    }

    fn place(&self, ports: (u32, u32)) -> Option<usize> {
        let mut all = std::iter::once(&self.kept).chain(&self.more);
        all.position(|kept| *kept == ports)
    }

    pub(super) fn has(&self, mount: &MountSpec) -> bool {
        self.mounts.iter().any(|m| m.guest_path == mount.guest_path)
    }
}

/// Dropped, the guest goes on as if nothing had been.
pub struct Frozen<'a> {
    vm: &'a Vm,
    pub snapshot: RamSnapshot,
    _hold: mpsc::Sender<()>,
}

impl Frozen<'_> {
    /// Adds the mounts and these connections, which nobody may use until this is dropped, to the
    /// snapshot. The guest will see the other connections end.
    pub fn keep(&mut self, streams: &[&VsockStream]) -> Result<()> {
        let mut ports = streams.iter().map(|stream| stream.ports());
        self.vm.p9.hold(true);
        self.snapshot.links = Some(Links {
            mounts: self.vm.p9.save()?,
            vsock: self.vm.vsock.save(),
            // No connection has the port 0.
            kept: ports.next().unwrap_or_default(),
            more: ports.collect(),
        });
        Ok(())
    }

    /// Ends the VM here: the guest does nothing more.
    pub fn stop(self) {
        self.vm.state.trigger_exit(0);
    }
}

impl Drop for Frozen<'_> {
    fn drop(&mut self) {
        if !self.vm.state.exited.load(Ordering::SeqCst) {
            self.vm.p9.hold(false);
        }
    }
}

impl Vm {
    /// Takes the memory, and keeps the guest where it was then.
    pub fn freeze(&self) -> Result<Frozen<'_>> {
        let (snapshot, hold) = self.capture(true)?;
        Ok(Frozen {
            vm: self,
            snapshot,
            _hold: hold,
        })
    }

    /// The connections that were kept with [`Frozen::keep`], in that order.
    pub fn take_kept(&self) -> Vec<VsockStream> {
        std::mem::take(&mut *self.kept.lock().unwrap())
    }
}

impl RamSnapshot {
    /// As [`RamSnapshot::save`], but not compressed and without a checksum.
    pub fn write_to(&self, writer: impl Write) -> Result<()> {
        let magic = if self.base_config.cpus > 1 {
            SMP_RAM_SNAPSHOT_MAGIC
        } else {
            RAM_SNAPSHOT_MAGIC
        };
        self.write_archive(writer, magic, &self.header()?)
    }

    /// Reads what [`RamSnapshot::write_to`] wrote, as [`RamSnapshot::load_with_config`] does.
    pub fn read_from(reader: impl std::io::Read, local: &VmConfig) -> Result<Self> {
        Self::read_archive(reader, local, None)
    }
}
