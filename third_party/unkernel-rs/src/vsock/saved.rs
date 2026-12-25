//! The host's side of connections, for a guest that goes on in another process.

use super::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SavedConn {
    local_port: u32,
    remote_port: u32,
    guest_initiated: bool,
    /// Received, and not read yet.
    rx: Vec<u8>,
    rx_cnt: u32,
    fwd_cnt: u32,
    sent_fwd: u32,
    peer_buf_alloc: u32,
    peer_fwd_cnt: u32,
    tx_cnt: u32,
    peer_shut_send: bool,
    peer_shut_rcv: bool,
    shut_sent: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SavedVsock {
    next_port: u32,
    conns: Vec<SavedConn>,
    to_guest: Vec<Vec<u8>>,
}

impl VsockHost {
    /// The guest must not run, and nobody use a connection that is to be kept.
    pub(crate) fn save(&self) -> SavedVsock {
        let st = self.state.lock().unwrap();
        let conns = st.conns.values().filter_map(|conn| {
            let c = conn.inner.lock().unwrap();
            (c.state == ConnState::Established).then(|| SavedConn {
                local_port: conn.local_port,
                remote_port: conn.remote_port,
                guest_initiated: conn.guest_initiated,
                rx: c.rx_buf.iter().copied().collect(),
                rx_cnt: c.rx_cnt,
                fwd_cnt: c.fwd_cnt,
                sent_fwd: c.sent_fwd,
                peer_buf_alloc: c.peer_buf_alloc,
                peer_fwd_cnt: c.peer_fwd_cnt,
                tx_cnt: c.tx_cnt,
                peer_shut_send: c.peer_shut_send,
                peer_shut_rcv: c.peer_shut_rcv,
                shut_sent: c.shut_sent,
            })
        });
        SavedVsock {
            next_port: st.next_port,
            conns: conns.collect(),
            to_guest: st.to_guest.iter().cloned().collect(),
        }
    }

    /// Whether the host still has the connection, which a guest asks as it goes on.
    pub(crate) fn has(&self, guest_port: u32, host_port: u32) -> bool {
        let st = self.state.lock().unwrap();
        st.conns.contains_key(&(host_port, guest_port))
    }

    /// Before the guest runs. The guest learns of the end of those that are dropped.
    pub(crate) fn restore(self: &Arc<Self>, saved: &SavedVsock) -> io::Result<Vec<VsockStream>> {
        let mut st = self.state.lock().unwrap();
        if saved.conns.len() > MAX_TOTAL_CONNS {
            return Err(io::ErrorKind::InvalidData.into());
        }
        st.next_port = saved.next_port.max(FIRST_HOST_PORT);
        for frame in &saved.to_guest {
            if !st.to_guest.push(frame.clone()) {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        let mut streams = Vec::new();
        for s in &saved.conns {
            if s.rx.len() > DEFAULT_BUF_ALLOC as usize {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let (local, remote) = (s.local_port, s.remote_port);
            let conn = ConnHandle::new(local, remote, ConnState::Established, s.guest_initiated);
            {
                let mut c = conn.inner.lock().unwrap();
                c.rx_buf.extend(&s.rx);
                c.rx_cnt = s.rx_cnt;
                c.fwd_cnt = s.fwd_cnt;
                c.sent_fwd = s.sent_fwd;
                c.peer_buf_alloc = s.peer_buf_alloc;
                c.peer_fwd_cnt = s.peer_fwd_cnt;
                c.tx_cnt = s.tx_cnt;
                c.peer_shut_send = s.peer_shut_send;
                c.peer_shut_rcv = s.peer_shut_rcv;
                c.shut_sent = s.shut_sent;
            }
            let conn = Arc::new(conn);
            st.conns.insert((local, remote), conn.clone());
            streams.push(VsockStream::new(self.clone(), conn));
        }
        Ok(streams)
    }
}

impl VsockStream {
    /// The host's port and the guest's.
    pub fn ports(&self) -> (u32, u32) {
        (self.lease.conn.local_port, self.lease.conn.remote_port)
    }

    pub fn is_closed(&self) -> bool {
        self.lease.conn.inner.lock().unwrap().state == ConnState::Closed
    }

    /// Returns when a read would not wait: also at the end.
    pub fn wait_readable(&self, deadline: Option<Instant>) -> io::Result<()> {
        let conn = &self.lease.conn;
        let mut c = conn.inner.lock().unwrap();
        while c.rx_buf.is_empty() && !c.peer_shut_send && c.state != ConnState::Closed {
            c = match remaining_time(deadline, "vsock read timed out")? {
                Some(wait) => conn.cv.wait_timeout(c, wait).unwrap().0,
                None => conn.cv.wait(c).unwrap(),
            };
        }
        Ok(())
    }

    /// Writes what the guest has room for, and says how much that was: nothing, if it has none for
    /// a moment.
    pub fn write_some(&self, data: &[u8]) -> io::Result<usize> {
        let (host, conn) = (&self.lease.host, &self.lease.conn);
        let max_payload = host.state.lock().unwrap().max_payload;
        let broken = || io::Error::from(io::ErrorKind::BrokenPipe);
        let mut asked = false;
        let count = loop {
            let mut c = conn.inner.lock().unwrap();
            if c.state == ConnState::Closed || c.peer_shut_rcv {
                return Err(broken());
            }
            let room = ConnHandle::peer_credit(&c) as usize;
            if room > 0 {
                let count = room.min(max_payload).min(data.len());
                c.tx_cnt = c.tx_cnt.wrapping_add(count as u32);
                break count;
            }
            if asked {
                return Ok(0);
            }
            asked = true;
            drop(c);
            if !host.send_conn_packet(conn, OP_CREDIT_REQUEST, 0, &[]) {
                return Err(broken());
            }
            let c = conn.inner.lock().unwrap();
            if ConnHandle::peer_credit(&c) == 0 {
                drop(conn.cv.wait_timeout(c, Duration::from_millis(100)).unwrap());
            }
        };
        if !host.send_conn_packet(conn, OP_RW, 0, &data[..count]) {
            return Err(broken());
        }
        Ok(count)
    }
}
