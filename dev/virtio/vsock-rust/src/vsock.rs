/*
 * Copyright (c) 2024 Google Inc. All rights reserved
 *
 * Permission is hereby granted, free of charge, to any person obtaining
 * a copy of this software and associated documentation files
 * (the "Software"), to deal in the Software without restriction,
 * including without limitation the rights to use, copy, modify, merge,
 * publish, distribute, sublicense, and/or sell copies of the Software,
 * and to permit persons to whom the Software is furnished to do so,
 * subject to the following conditions:
 *
 * The above copyright notice and this permission notice shall be
 * included in all copies or substantial portions of the Software.
 *
 * THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
 * EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
 * MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.
 * IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
 * CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT,
 * TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
 * SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
 */

#![deny(unsafe_op_in_unsafe_fn)]
use core::ffi::c_void;
use core::ffi::CStr;
use core::mem::drop;
use core::ops::Deref;
use core::ops::DerefMut;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
use core::ptr;
use core::ptr::eq;
use core::ptr::null_mut;
use core::sync::atomic::AtomicU32;
use core::sync::atomic::Ordering;
use core::time::Duration;

use alloc::borrow::ToOwned;
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::ffi::CString;
use alloc::string::String;
use alloc::string::ToString;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use log::debug;
use log::error;
use log::info;
use log::warn;

use peer_id::Uuid;
use rand::rand_get_bytes;
use rust_support::event::Event;
use rust_support::event::EVENT_FLAG_AUTOUNSIGNAL;
use rust_support::handle::IPC_HANDLE_POLL_HUP;
use rust_support::handle::IPC_HANDLE_POLL_MSG;
use rust_support::handle::IPC_HANDLE_POLL_READY;
use rust_support::handle::IPC_HANDLE_POLL_SEND_UNBLOCKED;
use rust_support::ipc::iovec_kern;
use rust_support::ipc::ipc_get_msg;
use rust_support::ipc::ipc_msg_info;
use rust_support::ipc::ipc_msg_kern;
use rust_support::ipc::ipc_port_accept;
use rust_support::ipc::ipc_port_connect_async_peer_id;
use rust_support::ipc::ipc_port_create;
use rust_support::ipc::ipc_port_publish;
use rust_support::ipc::ipc_put_msg;
use rust_support::ipc::ipc_read_msg;
use rust_support::ipc::ipc_send_msg;
use rust_support::ipc::IPC_CONNECT_WAIT_FOR_PORT;
use rust_support::ipc::IPC_PORT_ALLOW_TA_CONNECT;
use rust_support::ipc::IPC_PORT_PATH_MAX;
use rust_support::sync::Mutex;
use rust_support::sync::MutexGuard;
use rust_support::thread;
use rust_support::thread::sleep;
use rust_support::thread::Builder;
use rust_support::thread::Priority;
use trusty::create_event_pair;
use trusty::EventClient;
use trusty::EventSource;
use virtio_drivers_and_devices::device::socket;
use virtio_drivers_and_devices::device::socket::SocketError;
use virtio_drivers_and_devices::device::socket::VirtIOSocket;
use virtio_drivers_and_devices::device::socket::VsockAddr;
use virtio_drivers_and_devices::device::socket::VsockConnectionManager;
use virtio_drivers_and_devices::device::socket::VsockEvent;
use virtio_drivers_and_devices::device::socket::VsockEventType;
use virtio_drivers_and_devices::device::socket::VsockManager;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
use virtio_drivers_and_devices::transport::InterruptStatus;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
use virtio_drivers_and_devices::transport::SomeTransport;
use virtio_drivers_and_devices::transport::Transport;
use virtio_drivers_and_devices::Error as VirtioError;
use virtio_drivers_and_devices::Hal;
use virtio_drivers_and_devices::Lock;
use virtio_drivers_and_devices::LockFactory;
use virtio_drivers_and_devices::PAGE_SIZE;

use rust_support::handle::HandleRef;
use rust_support::handle_set::HandleSet;

use rust_support::Error as LkError;

// ['PORT_MAP'] and ['TIPC_TO_VSOCK_MAPPINGS'], are found in the src files defined by the
// 'INBOUND_PORTS_SRC' and 'OUTBOUND_PORTS_SRC' env variables respectively, which are
// set to `default_inbounds_ports.rs` and `default_outbound_ports.rs` by default.
include!(concat!(env!("TRUSTY_TOP"), "/", env!("INBOUND_PORTS_SRC")));
include!(concat!(env!("TRUSTY_TOP"), "/", env!("OUTBOUND_PORTS_SRC")));

use crate::err::Error;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
use crate::pci::hal::PciHal;
use crate::FFAClientId;

#[cfg(feature = "virtio_msg_device")]
use sm::VmRef;
// For non-TZ builds we can't import sm::VmRef since lib/sm and its rust bindings are not supported.
// Since vsock_{rx,tx}_loop take an Option<VmRef> arg and non-TZ builds always pass in None we
// redefine it as an arbitrary type for those builds.
#[cfg(not(feature = "virtio_msg_device"))]
pub(crate) struct VmRef;

const ACTIVE_TIMEOUT: Duration = Duration::from_secs(5);

const fn check_port_name(name: &'static CStr) -> &'static CStr {
    if name.to_bytes().len() >= IPC_PORT_PATH_MAX as usize {
        panic!("Port name exceeds the IPC_PORT_PATH_MAX limit");
    }
    name
}

#[derive(Debug, Clone, Copy)]
struct TipcPort {
    port: u32,
    name: &'static CStr,
}

impl TipcPort {
    /// Creates a new TipcPort, with compile-time validation of the name length.
    const fn new(port: u32, name: &'static CStr) -> Self {
        Self { port, name: check_port_name(name) }
    }
}

/// Finds the TIPC name associated with a given vsock port number.
fn get_port_name(port: u32) -> Option<&'static CStr> {
    PORT_MAP.iter().find(|entry| entry.port == port).map(|entry| entry.name)
}

// Different targets may support different vsock transports so we need this attribute to avoid
// breaking the build for targets that only construct a subset of them.
#[allow(dead_code)]
#[derive(Copy, Clone, PartialEq, Eq)]
pub(crate) enum TransportKind {
    DriverFFAMsg(FFAClientId),
    DeviceFFAMsg(FFAClientId),
    DriverPCI,
}

impl TransportKind {
    /// Returns true iff the transport type causes the rx event to be signaled
    /// which means we don't have to wait on the rx event with a timeout (poll).
    fn signals_rx_event(&self) -> bool {
        match self {
            #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
            Self::DriverPCI => true,
            Self::DeviceFFAMsg(..) => true,
            _ => false,
        }
    }

    fn get_name(&self) -> String {
        match self {
            Self::DeviceFFAMsg(id) => alloc::format!("ffa_device_{id}"),
            Self::DriverFFAMsg(id) => alloc::format!("ffa_driver__{id}"),
            Self::DriverPCI => "pci_driver".to_string(),
        }
    }
}

struct TipcToVsockMapping {
    /// Local port name to listen on.
    name: &'static CStr,

    /// Kind of transport used to connect to the destination.
    transport_kind: TransportKind,

    /// Destination address to connect to.
    addr: VsockAddr,

    /// List of allowed UUIDs that can connect to this port.
    /// All clients are allowed if this list is empty.
    allowed_uuids: &'static [Uuid],
}

#[cfg(any(feature = "tipc_vsock_forwarder", feature = "tipc_vsock_authmgr"))]
impl TipcToVsockMapping {
    const fn new(
        name: &'static CStr,
        transport_kind: TransportKind,
        addr: VsockAddr,
        allowed_uuids: &'static [Uuid],
    ) -> Self {
        Self { name: check_port_name(name), transport_kind, addr, allowed_uuids }
    }
}

// TODO (b/433489263): get this from FFA_PARTITION_INFO_GET
#[allow(dead_code)]
const TRUSTY_SP_ID: u16 = 0x8001u16;

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum VsockConnectionStatus {
    #[default]
    Invalid = 0,
    VsockOnly,
    TipcOnly,
    TipcConnecting,
    TipcSendBlocked,
    Active,
    TipcClosed,
    Closed,
}

#[derive(Copy, Clone)]
struct VsockConnectionMetadata {
    peer: VsockAddr,
    local_port: u32,
}

#[derive(Default)]
struct VsockConnectionState {
    status: VsockConnectionStatus,
    /// This field is mutable because the port name may be received later on port 0.
    tipc_port_name: Option<CString>,
    /// This field is mutable because it is initialized during connection setup,
    /// but it becomes effectively immutable once the connection is established.
    href: HandleRef<c_void>,
    tx_count: u64,
    tx_since_rx: u64,
    rx_count: u64,
    rx_since_tx: u64,
    /// buffers data if the tipc connection blocks. This field is lazily allocated when the first
    /// vsock data packet for a given connection is received. This avoids wasting memory on
    /// connections that are accepted but never end up being used
    rx_buffer: Option<Box<[u8]>>,
    rx_pending: usize, // how many bytes to send when tipc unblocks
}

struct VsockConnection {
    metadata: VsockConnectionMetadata,
    state: Mutex<VsockConnectionState>,
}

impl VsockConnection {
    fn new(peer: VsockAddr, local_port: u32) -> Self {
        Self {
            metadata: VsockConnectionMetadata { peer, local_port },
            state: Mutex::new(VsockConnectionState {
                status: VsockConnectionStatus::VsockOnly,
                rx_buffer: None,
                ..Default::default()
            }),
        }
    }

    fn print_stats(&self) {
        self.state.lock().print_stats(&self.metadata);
    }
}

impl VsockConnectionState {
    fn tipc_port_name(&self) -> &str {
        self.tipc_port_name
            .as_ref()
            .map(|s| s.to_str().expect("invalid port name"))
            .unwrap_or("(no port name)")
    }

    fn print_stats(&self, metadata: &VsockConnectionMetadata) {
        info!(
            "vsock: tx {:?} ({:>5?}) rx {:?} ({:>5?}) port: {}, remote {}, status {:?}",
            self.tx_since_rx,
            self.tx_count,
            self.rx_since_tx,
            self.rx_count,
            self.tipc_port_name(),
            metadata.peer.port,
            self.status
        );
    }

    fn tipc_try_send(&mut self) -> Result<(), Error> {
        debug_assert!(self.rx_pending > 0 && self.rx_pending < PAGE_SIZE);
        debug_assert!(
            self.status == VsockConnectionStatus::Active
                || self.status == VsockConnectionStatus::TipcSendBlocked
        );

        let iov_base = match &mut self.rx_buffer {
            Some(buffer) => buffer.as_mut_ptr().cast::<c_void>(),
            None => {
                warn!("tried to forward data to TIPC connection before first vsock data packet");
                return Err(LkError::ERR_BAD_STATE.into());
            }
        };

        let length = self.rx_pending;
        let mut iov = iovec_kern { iov_base, iov_len: length };
        let mut msg = ipc_msg_kern::new(&mut iov);

        // SAFETY:
        // `c.href.handle` is a handle attached to a tipc channel.
        // `msg` contains an `iov` which points to a buffer from which
        // the kernel can read `iov_len` bytes.
        let ret = unsafe { ipc_send_msg(self.href.handle(), &mut msg) };
        if ret == LkError::ERR_NOT_ENOUGH_BUFFER.into() {
            self.status = VsockConnectionStatus::TipcSendBlocked;
            return Ok(());
        } else if ret < 0 {
            error!("failed to send {length} bytes to {}: {ret} ", self.tipc_port_name());
            LkError::from_lk(ret)?;
        } else if ret as usize != length {
            // TODO: in streaming mode, this should not be an error. Instead, consume
            // the data that was sent and try sending the rest in the next message.
            error!("sent {ret} bytes but expected to send {length} bytes");
            return Err(LkError::ERR_BAD_LEN.into());
        }

        self.status = VsockConnectionStatus::Active;
        self.tx_since_rx = 0;
        self.rx_pending = 0;

        debug!("sent {length} bytes to {}", self.tipc_port_name());

        Ok(())
    }
}

/// The action to take after running the `f` closure in [`vsock_connection_lookup`].
#[derive(PartialEq, Eq)]
enum ConnectionStateAction {
    /// No action needs to be taken, so the connection stays open.
    None,

    /// TIPC has requested that the connection be closed.
    /// This closes the connection and waits for the peer to acknowledge before removing it.
    Close,

    /// We want to close the connection and remove it
    /// without waiting for the peer to acknowledge it,
    /// such as when there is an error (but also potentially other reasons).
    Remove,
}

fn vsock_connection_update(
    connections: &Mutex<Vec<Arc<VsockConnection>>>,
    c: Arc<VsockConnection>,
    action: ConnectionStateAction,
) -> Result<(), ()> {
    let remove_connection = {
        let mut connection_locked = c.state.lock();
        vsock_connection_close(&c.metadata, &mut connection_locked, action)
    };
    if remove_connection {
        let mut connections_locked = connections.lock();
        // The index above may have been invalidated if another thread removed a connection after we
        // released the connections lock so we need to recompute it. Since we already have an
        // Arc to the VsockConnection we need to close we can just compare the pointer addresses
        // instead of checking the VsockConnection fields.
        // TODO: Use the slotmap crate to avoid needing to recompute the index
        let index =
            connections_locked.iter().position(|lc| Arc::ptr_eq(&c, lc)).ok_or(()).inspect_err(
                |_| {
                    warn!("missing expected connection in connections list");
                },
            )?;
        connections_locked.swap_remove(index);
    }

    Ok(())
}

fn vsock_connection_lookup_by(
    connections: &Mutex<Vec<Arc<VsockConnection>>>,
    predicate: impl Fn(&Arc<VsockConnection>) -> bool,
    f: impl FnOnce(&Arc<VsockConnection>) -> ConnectionStateAction,
) -> Result<(), ()> {
    // We need to release the connections lock before calling the closure `f` below so clone the
    // connection `Arc` to get an owned value without a lifetime tied to the connections mutex
    // guard.
    let c = connections.lock().iter().find(|&x| predicate(x)).map(Arc::clone).ok_or(())?;
    let action = f(&c);
    if action == ConnectionStateAction::None {
        return Ok(());
    }

    vsock_connection_update(connections, c, action)?;

    Ok(())
}

fn vsock_connection_lookup_peer(
    connections: &Mutex<Vec<Arc<VsockConnection>>>,
    peer: VsockAddr,
    local_port: u32,
    f: impl FnOnce(&Arc<VsockConnection>) -> ConnectionStateAction,
) -> Result<(), ()> {
    vsock_connection_lookup_by(
        connections,
        |c: &Arc<VsockConnection>| c.metadata.peer == peer && c.metadata.local_port == local_port,
        f,
    )
}

fn vsock_connection_lookup_cookie(
    connections: &Mutex<Vec<Arc<VsockConnection>>>,
    cookie: *mut c_void,
    f: impl FnOnce(&Arc<VsockConnection>) -> ConnectionStateAction,
) -> Result<(), ()> {
    vsock_connection_lookup_by(
        connections,
        |c: &Arc<VsockConnection>| eq(Arc::as_ptr(c).cast::<c_void>(), cookie),
        f,
    )
}

fn vsock_connection_close(
    metadata: &VsockConnectionMetadata,
    state: &mut VsockConnectionState,
    action: ConnectionStateAction,
) -> bool {
    info!(
        "remote_port {}, tipc_port_name {}, status {:?}",
        metadata.peer.port,
        state.tipc_port_name(),
        state.status
    );

    if state.status == VsockConnectionStatus::VsockOnly {
        info!("tipc vsock only connection closed");
        state.status = VsockConnectionStatus::TipcClosed;
    }

    if state.status == VsockConnectionStatus::Active
        || state.status == VsockConnectionStatus::TipcConnecting
        || state.status == VsockConnectionStatus::TipcSendBlocked
        || state.status == VsockConnectionStatus::TipcOnly
    {
        // The handle set owns the only reference we have to the handle and
        // handle_set_wait might have already returned a pointer to c
        state.href.detach();
        state.href.handle_close();
        state.href.set_cookie(null_mut());
        info!("tipc handle closed");
        state.status = VsockConnectionStatus::TipcClosed;
    }
    if action == ConnectionStateAction::Remove && state.status == VsockConnectionStatus::TipcClosed
    {
        info!("vsock closed");
        state.status = VsockConnectionStatus::Closed;
    }
    if state.status == VsockConnectionStatus::Closed && state.href.cookie().is_null() {
        info!("remove connection");
        state.print_stats(metadata);
        return true; // remove connection
    }
    false // keep connection
}

// Bitflags for the VsockRxEvent wake_reason field. Enum variants must be smaller than 32 since this
// field is an AtomicU32
#[repr(u32)]
enum WakeReasonFlag {
    Terminate = 0,
    QueueEvent = 1,
}

pub(crate) struct VsockRxEvent {
    event: Event,
    wake_reason: AtomicU32,
}

impl VsockRxEvent {
    const NONE: u32 = 0;
    pub(crate) const TERMINATE: u32 = 1 << WakeReasonFlag::Terminate as u32;
    pub(crate) const QUEUE_EVENT: u32 = 1 << WakeReasonFlag::QueueEvent as u32;

    #[allow(dead_code)]
    pub(crate) fn signal(&self, event: u32) {
        self.wake_reason.fetch_or(event, Ordering::Relaxed);
        self.event.signal();
    }
}

enum VsockTxActionKind {
    CreditUpdate,
    Reset(Option<Arc<VsockConnection>>),
    Accept(socket::Connection),
}

struct VsockTxAction {
    metadata: VsockConnectionMetadata,
    kind: VsockTxActionKind,
}

// The rx thread may need to take an action (e.g. accepting/resetting a connection, sending a
// credit update) in response to receiving a vsock packet or the state of the TIPC connection once
// it forwards data received from the vsock side. However each thread should only use one virtqueue
// so this shared queue allows the rx thread to signal the tx thread when it needs it to send
// something on its behalf on the tx virtqueue. Calling the `enqueue_action` method pushes the
// requested action onto the queue and signals an event source which the tx thread is waiting on
// via the corresponding event client. This triggers the handle_set_wait in the tx thread to then
// perform the action using the tx virtqueue.
struct VsockTxActionQueue {
    // signaled from the rx thread when it needs to perform an action that requires using the tx
    // virtqueue
    source: EventSource,
    // added to the handle set the tx thread waits on
    client: EventClient,
    queue: Mutex<VecDeque<VsockTxAction>>,
}

impl VsockTxActionQueue {
    pub fn new(evt_name: String) -> Self {
        let evt_name =
            CString::new(evt_name).expect("event source name should not include internal 0 byte");
        let (source, client) = create_event_pair(evt_name, *Uuid::kernel())
            .expect("could not create event source/client pair");
        Self { source, client, queue: Mutex::new(VecDeque::new()) }
    }

    pub fn enqueue_action(&self, a: VsockTxAction) -> Result<(), LkError> {
        // TODO: `push_back` may allocate. We need resource limits here so a
        // malicious peer can't trigger unlimited memory use.
        self.queue.lock().push_back(a);
        self.source.signal()
    }
}

pub struct VsockDevice<M>
where
    M: VsockManager,
{
    connections: Mutex<Vec<Arc<VsockConnection>>>,
    handle_set: HandleSet<c_void>,
    connection_manager: M,
    vsock_drop: Arc<Event>,
    rx_event: Arc<VsockRxEvent>,
    tx_action_queue: VsockTxActionQueue,
}

impl<M> VsockDevice<M>
where
    M: VsockManager,
{
    pub(crate) fn new(manager: M, transport_kind: TransportKind) -> Self {
        let rx_event = VsockRxEvent {
            event: Event::new(false, EVENT_FLAG_AUTOUNSIGNAL),
            wake_reason: AtomicU32::new(VsockRxEvent::NONE),
        };
        // Builds with multiple drivers/devices (e.g. pVM builds) need a unique suffix to
        // differentiate the event sources for the different drivers/devices
        let evt_name = "vsock-tx-action-queue-".to_string() + &transport_kind.get_name();
        let tx_action_queue = VsockTxActionQueue::new(evt_name);

        Self {
            connections: Mutex::new(Vec::new()),
            handle_set: HandleSet::new(),
            connection_manager: manager,
            vsock_drop: Arc::new(Event::new(false, EVENT_FLAG_AUTOUNSIGNAL)),
            rx_event: Arc::new(rx_event),
            tx_action_queue,
        }
    }

    fn close_all_connections(&self) {
        let conns = self.connections.lock().drain(..).collect::<Vec<_>>();
        for c in conns {
            vsock_connection_close(&c.metadata, &mut c.state.lock(), ConnectionStateAction::Remove);
        }
    }

    // Some builds may not need to get an event to wait for the VsockDevice to drop (e.g. in cases
    // like pVM builds where we know the peer will always be there). We allow this function to
    // remain unused in those builds instead of gating to avoid needing to gate individual imports
    // as well.
    #[allow(dead_code)]
    pub(crate) fn get_vsock_drop_event(&self) -> Arc<Event> {
        self.vsock_drop.clone()
    }

    #[allow(dead_code)]
    pub(crate) fn get_vsock_rx_event(&self) -> Arc<VsockRxEvent> {
        self.rx_event.clone()
    }

    fn port_is_listening(&self, port: u32) -> bool {
        get_port_name(port).is_some()
    }

    fn vsock_rx_op_request(
        &self,
        transport_kind: TransportKind,
        peer: VsockAddr,
        local: VsockAddr,
    ) -> Result<(), Error> {
        debug!("dst_port {}, src_port {}", local.port, peer.port);

        // do we already have a connection?
        let mut guard = self.connections.lock();
        if guard.deref().iter().any(|connection| {
            connection.metadata.peer == peer && connection.metadata.local_port == local.port
        }) {
            return Err(LkError::ERR_ALREADY_EXISTS.into());
        };

        let c = Arc::new(VsockConnection::new(peer, local.port));
        let port_name = get_port_name(local.port).ok_or(LkError::ERR_OUT_OF_RANGE)?;
        if port_name != c"" {
            let mut state = c.state.lock();
            state.tipc_port_name = Some(port_name.to_owned());
            self.vsock_connect_tipc(transport_kind, &c, &mut state)?;
        }
        guard.deref_mut().push(c);

        Ok(())
    }

    fn vsock_connect_on_rx(
        &self,
        connection: &Arc<VsockConnection>,
        transport_kind: TransportKind,
        length: usize,
        source: VsockAddr,
        destination: VsockAddr,
    ) -> Result<(), Error> {
        // destination port should be zero or one, otherwise, connection should not
        // be in VsockOnly state (not already connected/connecting to tipc).
        assert!(get_port_name(destination.port) == Some(c""));

        let mut buffer = [0; IPC_PORT_PATH_MAX as usize];
        assert!(length < buffer.len());
        let mut data_len =
            self.connection_manager.recv(source, destination.port, &mut buffer).unwrap();
        assert!(data_len == length);
        // allow manual connect from nc in line mode
        if buffer[data_len - 1] == b'\n' as _ {
            data_len -= 1;
        }
        let port_name = &buffer[0..data_len];
        info!("port_name is {port_name:?}");

        let mut state = connection.state.lock();
        // should not contain any null bytes
        state.tipc_port_name = CString::new(port_name).ok();
        info!("tipc port name set to {}", state.tipc_port_name());

        self.vsock_connect_tipc(transport_kind, connection, &mut state)
    }

    fn create_tipc_ports(
        &self,
        transport_kind: TransportKind,
    ) -> [HandleRef<c_void>; TIPC_TO_VSOCK_MAPPINGS.len()] {
        let mut port_hrefs: [HandleRef<c_void>; TIPC_TO_VSOCK_MAPPINGS.len()] = Default::default();
        for (port, phref) in TIPC_TO_VSOCK_MAPPINGS.iter().zip(port_hrefs.iter_mut()) {
            if port.transport_kind != transport_kind {
                continue;
            }

            // SAFETY:
            // - `sid` is a valid uuid with static lifetime
            // - `path` points to a null-terminated C-string. The null byte was appended by
            //   `CString::new`.
            // - `num_recv_bufs` is a primitive value.
            // - `recv_buf_size` is a primitive value.
            // - `flags` contains a flag value accepted by the callee
            // - `phandle_ptr` points to memory that the kernel can store a pointer into
            //   after the callee returns.
            let ret = unsafe {
                ipc_port_create(
                    Uuid::zero(),
                    port.name.as_ptr(),
                    1,
                    PAGE_SIZE,
                    IPC_PORT_ALLOW_TA_CONNECT,
                    &raw mut (*phref.as_mut_ptr()).handle,
                )
            };
            if ret != 0 {
                warn!("failed to create {:?}, remote {:?}, err {ret}", port.name, port.addr);
                continue;
            }

            // SAFETY:
            // - `phandle` is a valid port handle from ipc_port_create
            let ret = unsafe { ipc_port_publish(phref.handle()) };
            if ret != 0 {
                warn!("failed to publish {:?}, remote {:?}, err {ret}", port.name, port.addr);
                phref.handle_close();
                continue;
            }

            phref.set_emask(!0);
            if let Err(e) = self.handle_set.attach(phref) {
                warn!("failed to attach port {:?}, remote {:?}, err {e}", port.name, port.addr);
                phref.handle_close();
                continue;
            };

            debug!("tipc to vsock mapping enabled on port {:?}", port.name);
        }

        port_hrefs
    }

    fn tipc_connect_vsock(
        &self,
        port: &TipcToVsockMapping,
        href: &mut HandleRef<c_void>,
    ) -> Result<(), Error> {
        debug!("got tipc connection on {:?}", port.name);

        // Pick a random unused 32-bit source port; the probability
        // of collision should be pretty low if we pick randomly.
        let mut src_port;
        loop {
            let mut src_port_bytes = [0; 4];
            rand_get_bytes(&mut src_port_bytes[..]);
            src_port = u32::from_ne_bytes(src_port_bytes);
            if !self.port_is_listening(src_port) {
                // Don't use listening port numbers for outgoing connections
                // to avoid conflicts with incoming connections.
                break;
            }
        }

        let c = Arc::new(VsockConnection::new(port.addr, src_port));
        let mut state = c.state.lock();
        state.tipc_port_name = Some(port.name.to_owned());
        state.status = VsockConnectionStatus::TipcOnly;

        // Initialize the cookie here so vsock_connection_lookup_cookie works
        // correctly past this point. See comment in vsock_connect_tipc w.r.t.
        // the choice of what to use as the cookie.
        let cookie = Arc::as_ptr(&c) as *mut c_void;
        state.href.set_cookie(cookie);
        state.href.set_emask(!0);
        state.href.set_id(c.metadata.peer.port);

        let mut peer_uuid_ptr = core::ptr::null();
        // SAFETY:
        // - `phandle` is a valid port from href
        // - `chandle` is a zeroed HandleRef from c
        // - `peer` is the zero-initialized pointer from above
        let ret = unsafe {
            ipc_port_accept(
                href.handle(),
                &raw mut (*state.href.as_mut_ptr()).handle,
                &raw mut peer_uuid_ptr,
            )
        };
        if ret < 0 {
            error!("failed to accept connection on {:?}: {ret} ", port.name);
            LkError::from_lk(ret)?;
        }

        debug_assert!(!peer_uuid_ptr.is_null());
        // SAFETY:
        //   Since `ipc_port_accept` returned without error, it has stored into `peer_uuid_ptr` a
        //   non-null pointer which is valid for reads of the type `uuid`.
        let peer_uuid = unsafe { *peer_uuid_ptr };
        if !port.allowed_uuids.is_empty() && !port.allowed_uuids.contains(&peer_uuid) {
            error!("client {:?} not allowed on {:?}: {ret} ", peer_uuid, port.name);
            state.href.handle_close();
            return Err(LkError::ERR_NOT_ALLOWED.into());
        }
        drop(state);
        // Connection is ready, push it to the list
        self.connections.lock().push(c.clone());

        // TODO: `connect` might return `SocketDeviceError(ConnectionExists)`
        // if we picked a source port that is already in use; in that case
        // we should re-roll and try again.
        if let Err(e) = self.connection_manager.connect(port.addr, src_port) {
            c.state.lock().href.handle_close();
            // Remove the connection from the list.
            // TODO: Use a constant time algorithm here.
            self.connections.lock().retain(|lc| !Arc::ptr_eq(&c, lc));
            return Err(Error::Virtio(e));
        }

        debug!("accepted tipc connection on {:?}", port.name);

        Ok(())
    }

    fn vsock_connect_tipc(
        &self,
        transport_kind: TransportKind,
        c: &Arc<VsockConnection>,
        state: &mut VsockConnectionState,
    ) -> Result<(), Error> {
        let port_name = state.tipc_port_name.as_ref().expect("tipc port name has been set");
        // invariant: port_name.count_bytes() + 1 <= IPC_PORT_PATH_MAX
        debug_assert!(port_name.count_bytes() < IPC_PORT_PATH_MAX as usize);
        let peer_id = match transport_kind {
            TransportKind::DeviceFFAMsg(ffa_id) | TransportKind::DriverFFAMsg(ffa_id) => {
                peer_id::TrustyPeerIdStorageSized::from_concrete(
                    &peer_id::trusty_peer_id_vmid_ffa::new(ffa_id),
                )
            }
            TransportKind::DriverPCI => {
                peer_id::TrustyPeerIdStorageSized::from_concrete(&peer_id::trusty_peer_id_uuid {
                    kind: peer_id::TRUSTY_PEER_ID_KIND_UUID,
                    id: *Uuid::zero(),
                })
            }
        };

        let (peer_id_ptr, peer_id_len) = peer_id.as_generic().into_raw_parts();

        // SAFETY:
        // - `sid`` is a valid uuid with static lifetime
        // - `path` points to a null-terminated C-string. The null byte was appended by
        //   `CString::new`.
        // - `max_path` is the length of `path` in bytes including the null terminator.
        //   It is always less than or equal to IPC_PORT_PATH_MAX.
        // - `flags` contains a flag value accepted by the callee
        // - `chandle_ptr` points to memory that the kernel can store a pointer into
        //   after the callee returns.
        let ret = unsafe {
            ipc_port_connect_async_peer_id(
                peer_id_ptr,
                peer_id_len,
                port_name.as_ptr(),
                port_name.count_bytes() + 1, /* count_bytes excludes null-byte */
                IPC_CONNECT_WAIT_FOR_PORT,
                &mut (*state.href.as_mut_ptr()).handle,
            )
        };
        if ret != 0 {
            warn!(
                "failed to connect to {}, remote {}, connect err {ret}",
                state.tipc_port_name(),
                c.metadata.peer.port
            )
        }

        debug!(
            "wait for connection to {}, remote {}",
            state.tipc_port_name(),
            c.metadata.peer.port
        );

        state.status = VsockConnectionStatus::TipcConnecting;

        // We cannot use the address of the connection as the cookie as it may move.
        // Use the heap address of the `handle_ref` instead as it will not get moved.
        let cookie = Arc::as_ptr(c) as *mut c_void;
        state.href.set_cookie(cookie);
        state.href.set_emask(!0);
        state.href.set_id(c.metadata.peer.port);

        self.handle_set.attach(&mut state.href).map_err(|e| {
            state.href.handle_close();
            Error::Lk(e)
        })
    }

    fn vsock_rx_channel(
        &self,
        connection: &VsockConnection,
        length: usize,
        source: VsockAddr,
        destination: VsockAddr,
    ) -> Result<(), Error> {
        let mut state = connection.state.lock();
        assert_eq!(state.status, VsockConnectionStatus::Active);

        // Make rx_buffer twice as large as the vsock connection rx buffer such
        // that we can buffer pending messages if TIPC blocks.
        //
        // TODO: the ideal rx_buffer size depends on the connection so it might
        // be worthwhile to dynamically re-size the buffer in response to tipc
        // blocking or unblocking.
        let rx_buffer_len = 2 * PAGE_SIZE;
        let rx_buffer =
            state.rx_buffer.get_or_insert_with(|| vec![0u8; rx_buffer_len].into_boxed_slice());

        // multiple messages may be available when we call recv but we want to forward
        // them on the tipc connection one by one. Pass a slice of the rx_buffer so
        // we only drain the number of bytes that correspond to a single vsock event.
        state.rx_pending = self
            .connection_manager
            .recv(source, destination.port, &mut rx_buffer[..length])
            .unwrap();

        // TODO: handle large messages properly
        assert_eq!(state.rx_pending, length);

        state.rx_count += 1;
        state.rx_since_tx += 1;

        state.tipc_try_send()?;
        drop(state);

        self.tx_action_queue.enqueue_action(VsockTxAction {
            metadata: connection.metadata,
            kind: VsockTxActionKind::CreditUpdate,
        })?;

        Ok(())
    }

    fn vsock_enqueue_reset(
        &self,
        peer: VsockAddr,
        local_port: u32,
        connection: Option<Arc<VsockConnection>>,
    ) {
        if let Err(e) = self.tx_action_queue.enqueue_action(VsockTxAction {
            metadata: VsockConnectionMetadata { peer, local_port },
            kind: VsockTxActionKind::Reset(connection),
        }) {
            error!("failed to enqueue reset: {e:?}");
        }
    }

    fn print_stats(&self) {
        let guard = self.connections.lock();
        let connections = guard.deref();
        for connection in connections {
            connection.print_stats();
        }
    }
}

#[repr(transparent)]
pub(crate) struct MutexWrapper<T>(Mutex<T>);

impl<T: Send> Lock<T> for MutexWrapper<T> {
    type Guard<'a>
        = MutexGuard<'a, T>
    where
        T: 'a;

    fn new(data: T) -> Self {
        Self(Mutex::new(data))
    }

    fn lock<'a>(&'a self) -> Self::Guard<'a> {
        self.0.lock()
    }
}

pub(crate) struct MutexFactory;

impl LockFactory for MutexFactory {
    type Lock<T>
        = MutexWrapper<T>
    where
        T: Send;
}

/// # Safety
///
/// This function is a Trusty interrupt handler. The code registering the handler
/// must ensure the following preconditions:
///
/// 1. **Validity**:
///    - `arg` must be a non-null, dereferenceable, properly-aligned pointer to
///      an initialized `VsockDevice<VsockConnectionManager<PciHal, SomeTransport>>`.
///    - The underlying `VsockDevice` must be ready to acknowledge interrupts.
///
/// 2. **Aliasing & Concurrency**:
///    - This function creates a shared reference to the `VsockDevice`. The code
///      registering the handler must ensure that no mutable references to the
///      `VsockDevice` exist when the handler is invoked by the Trusty kernel.
///
/// 3. **Lifetime**: The memory pointed to by `arg` must remain valid and pinned
///    for the entire duration of this function execution and as long as this
///    function is registered as an interrupt handler.
///
/// Note that these requirements subsume the rules for safe pointer-to-reference
/// conversion.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
unsafe extern "C" fn vsock_pci_interrupt(
    arg: *mut core::ffi::c_void,
) -> rust_support::interrupt::handler_return {
    let device_raw =
        arg as *const VsockDevice<VsockConnectionManager<PciHal, SomeTransport, MutexFactory>>;

    // SAFETY:
    // - `device` satisfy pointer to reference conversion requirements
    //   per the function preconditions.
    let device = unsafe { device_raw.as_ref().expect("non-null pointer") };

    // SAFETY:
    // - `device.connection_manager` is a valid reference because it was obtained from `device`
    //    which is guaranteed valid by the function preconditions.
    // - `device.connection_manager` points to an initialized VsockManager impl which is ready
    //    to acknowledge underlying PCI transport per the function preconditions.
    // - **Concurrency**: Safe because `ack_interrupt` performs an MMIO operation
    //   (read-to-clear) on the ISR register. It does not modify Rust-managed memory,
    //   and the driver guarantees it does not access these specific hardware bits
    //   from the rx/tx threads.
    let res = unsafe { VsockConnectionManager::ack_interrupt(&device.connection_manager) };
    match res {
        InterruptStatus::QUEUE_INTERRUPT => {
            device.rx_event.signal(VsockRxEvent::QUEUE_EVENT);

            rust_support::interrupt::handler_return::INT_RESCHEDULE
        }
        InterruptStatus::DEVICE_CONFIGURATION_INTERRUPT => {
            error!("Device configuration interrupts are not supported.");
            rust_support::interrupt::handler_return::INT_NO_RESCHEDULE
        }
        unknown => {
            error!("Unknown interrupt kind: {:#b}", unknown.bits());
            rust_support::interrupt::handler_return::INT_NO_RESCHEDULE
        }
    }
}

// The unused VM ref argument is only passed in if the peer is a VM. When this function returns the
// VmRef gets dropped decreasing the VM's refcount by 1. The Arc<VsockDevice> also gets dropped. If
// it's the last refcount that triggers the VsockDevice Drop impl which signals the `vsock_drop`
// event.
pub(crate) fn vsock_rx_loop<M>(
    device: Arc<VsockDevice<M>>,
    transport_kind: TransportKind,
    _vm_ref: Option<VmRef>,
) -> Result<(), Error>
where
    M: VsockManager,
{
    const TEN_MS: Duration = Duration::from_millis(10);
    let mut pending: VecDeque<VsockEvent> = VecDeque::new();
    let mut terminate = false;

    debug!("starting vsock_rx_loop");

    // Accept connections on port zero and each name port in the port map
    for entry in PORT_MAP {
        device.connection_manager.listen(entry.port);
    }

    loop {
        // TODO: handle case where poll returns SocketError::OutputBufferTooShort
        while let Some(ev) = device.connection_manager.poll_direct().expect("poll failed") {
            // TODO: when pending is empty, skip the push-pop of one element
            pending.push_back(ev);
        }
        let event = pending.pop_front();

        if event.is_none() {
            if terminate {
                debug!("stopping vsock_rx_loop");
                device.close_all_connections();
                return Ok(());
            }

            let res = if transport_kind.signals_rx_event() {
                device.rx_event.event.wait();
                Ok(())
            } else {
                device.rx_event.event.wait_timeout(TEN_MS)
            };
            match res {
                Ok(()) => {
                    let wake_reason = device.rx_event.wake_reason.load(Ordering::Relaxed);
                    if (wake_reason & VsockRxEvent::QUEUE_EVENT) != 0 {
                        // Clear the QUEUE_EVENT bit. There is no time-of-check-to-time-of-use
                        // (TOCTTOU) problem here since this is the only place we read and
                        // clear the bit. If an interrupt comes in and causes the bit to be
                        // set after we read it here but before it is cleared, we do not miss
                        // the queue event because we will process all events on the rx queues
                        // before we go back to waiting for events (and thus rely on this bit).
                        device
                            .rx_event
                            .wake_reason
                            .fetch_xor(VsockRxEvent::QUEUE_EVENT, Ordering::Relaxed);
                    }
                    if (wake_reason & VsockRxEvent::TERMINATE) != 0 {
                        // When terminate is set, we shouldn't be waiting or woken up
                        assert!(!terminate);
                        // We might have rx events to process so flag the termination event
                        // and process any pending and incoming events before exiting loop.
                        terminate = true;
                    }
                }
                Err(LkError::ERR_TIMED_OUT) => (),
                Err(e) => {
                    unreachable!("failed to wait for rx loop event {e:?}")
                }
            }
            continue;
        }

        let VsockEvent { source, destination, event_type, buffer_status, mut new_connection } =
            event.unwrap();

        match event_type {
            VsockEventType::ConnectionRequest => {
                if let Err(e) = device.vsock_rx_op_request(transport_kind, source, destination) {
                    error!("error during vsock connection request: {e:?}");
                    device.vsock_enqueue_reset(source, destination.port, None);
                } else if let Some(c) = new_connection.take() {
                    if let Err(e) = device.tx_action_queue.enqueue_action(VsockTxAction {
                        metadata: VsockConnectionMetadata {
                            peer: source,
                            local_port: destination.port,
                        },
                        kind: VsockTxActionKind::Accept(c),
                    }) {
                        error!("failed to enqueue accept: {e:?}");
                        device.vsock_enqueue_reset(source, destination.port, None);
                    }
                }
            }
            VsockEventType::Connected => {
                debug!("connected destination: {destination:?}");

                let lp = destination.port;
                let _ =
                    vsock_connection_lookup_peer(&device.connections, source, lp, |connection| {
                        let mut state = connection.state.lock();
                        debug_assert!(state.status == VsockConnectionStatus::TipcOnly);

                        if let Err(e) = device.handle_set.attach(&mut state.href) {
                            error!("failed to attach connection: {e:?}");
                            device.vsock_enqueue_reset(
                                connection.metadata.peer,
                                connection.metadata.local_port,
                                Some(connection.clone()),
                            );
                            return ConnectionStateAction::Close;
                        }

                        state.status = VsockConnectionStatus::Active;
                        ConnectionStateAction::None
                    })
                    .inspect_err(|e| {
                        warn!(
                            "got packet for unknown connection {source:?}, local port {lp}: {e:?}"
                        );
                        device.vsock_enqueue_reset(source, lp, None);
                    });
            }
            VsockEventType::Received { length } => {
                debug!("recv destination: {destination:?}");

                let lp = destination.port;
                let _ =
                    vsock_connection_lookup_peer(&device.connections, source, lp, |connection| {
                        let status = connection.state.lock().status;
                        let res = match status {
                            VsockConnectionStatus::VsockOnly => device.vsock_connect_on_rx(
                                connection,
                                transport_kind,
                                length,
                                source,
                                destination,
                            ),
                            VsockConnectionStatus::Active => {
                                device.vsock_rx_channel(connection, length, source, destination)
                            }
                            // We requeue a vsock event in these two connection states:
                            // 1. `TipcConnecting`: The underlying TIPC connection is not yet ready.
                            //    Requeuing the event here fixes a race condition (b/406418102) and
                            //    allows the client to use the standard vsock protocol which does not
                            //    include a way to tell the peer to retry the connection attempt. In the
                            //    case where the TIPC port name will be sent in the first message the
                            //    client should wait for the status byte so we send a reset if we get
                            //    data in this state.
                            // 2. `TipcSendBlocked`: The TIPC connection is ready but last attempt to
                            //    send data on the connection blocked due to lack of buffer space.
                            VsockConnectionStatus::TipcConnecting
                            | VsockConnectionStatus::TipcSendBlocked => {
                                // TODO (b/443749488): Make whether a port name is expected or not more
                                // explicit in the VsockConnectionStatus
                                let port_name_expected = get_port_name(lp) == Some(c"");
                                if status == VsockConnectionStatus::TipcConnecting
                                    && port_name_expected
                                {
                                    warn!("got data while still waiting for tipc connection");
                                    Err(LkError::ERR_BAD_STATE.into())
                                } else {
                                    // Requeue pending event. This cannot always go at the back
                                    // since there may be other vsock packets for the same
                                    // connection pending. Instead we find the next pending vsock
                                    // packet for the connection and insert it before that. If there
                                    // are no other pending vsock packets we place it at the back.
                                    let requeued_event = VsockEvent {
                                        source,
                                        destination,
                                        event_type,
                                        buffer_status,
                                        new_connection: None,
                                    };
                                    let idx_next_event = pending.iter().position(|ev| {
                                        ev.source == source && ev.destination == destination
                                    });
                                    match idx_next_event {
                                        Some(idx) => pending.insert(idx, requeued_event),
                                        None => pending.push_back(requeued_event),
                                    }
                                    // NOTE: on one hand, we want to wait for the tipc connection to become ready
                                    // or unblocked. on the other, we want to pick up incoming events as soon as we
                                    // can. As a compromise we sleep here if there was only one pending vsock event
                                    // at the start of the iteration. Note that we may have received other vsock
                                    // packets during this iteration so those will be handled after the sleep.
                                    // Sleeping conditionally should reduce the chance of filling the virtqueue
                                    // though which we initialize with only 8 descriptors.
                                    // TODO: We could wait on an event here rather than sleeping until tipc is ready.
                                    if pending.len() == 1 {
                                        sleep(TEN_MS);
                                    }
                                    Ok(())
                                }
                            }
                            s => {
                                error!("got data for connection in status {s:?}");
                                Err(LkError::ERR_BAD_STATE.into())
                            }
                        };
                        if let Err(e) = res {
                            error!("failed to receive data from vsock connection:  {e:?}");
                            device.vsock_enqueue_reset(
                                connection.metadata.peer,
                                connection.metadata.local_port,
                                Some(connection.clone()),
                            );
                            return ConnectionStateAction::Close;
                        }
                        ConnectionStateAction::None
                    })
                    .inspect_err(|_| {
                        warn!("got packet for unknown connection");
                    });
            }
            VsockEventType::Disconnected { reason } => {
                // VsockEventType::Disconnected can correspond to either VIRTIO_VSOCK_OP_SHUTDOWN or
                // VIRTIO_VSOCK_OP_RST. A clean disconnect is normally achieved by sending a
                // shutdown followed by a reset response from the peer. If no reset is received
                // within an implementation-specified amount of time, a reset packet is sent to
                // forcibly disconnect the socket. This means that this branch may be executed twice
                // per connection (once for the shutdown and the second time if a reset is received)
                debug!("received disconnect packet from peer. reason: {reason:?}");

                let available_bytes = device
                    .connection_manager
                    .recv_buffer_available_bytes(source, destination.port)
                    .unwrap_or_default();
                assert_eq!(available_bytes, 0);

                let lp = destination.port;
                let _ =
                    vsock_connection_lookup_peer(&device.connections, source, lp, |connection| {
                        if reason == socket::DisconnectReason::Shutdown {
                            device.vsock_enqueue_reset(
                                connection.metadata.peer,
                                connection.metadata.local_port,
                                Some(connection.clone()),
                            );

                            return ConnectionStateAction::Close;
                        }

                        ConnectionStateAction::Remove
                    })
                    .inspect_err(|_| {
                        warn!("got disconnect ({reason:?}) for unknown connection");
                    });
            }
            VsockEventType::CreditUpdate => { /* nothing to do */ }
            VsockEventType::CreditRequest => {
                // TODO: needed to make simplified poll work like version used in tip-of-tree
                device
                    .tx_action_queue
                    .enqueue_action(VsockTxAction {
                        metadata: VsockConnectionMetadata {
                            peer: source,
                            local_port: destination.port,
                        },
                        kind: VsockTxActionKind::CreditUpdate,
                    })
                    .unwrap();
            }
        }
    }
}

// This function takes an evt_client if the peer is a VM which may be torn down. It waits on the
// event client's handle for a potential VM destruction event and once it receives it this thread
// just notifies the client source and returns. The unused VM ref is also only passed in if the peer
// is a VM. When this function returns the VmRef gets dropped decreasing the VM's refcount by 1.
// The Arc<VsockDevice> also gets dropped. If it's the last refcount that triggers the VsockDevice
// Drop impl which signals the `vsock_drop` event.
//
// Note that the evt_client argument is separate from the event client that this function listens on
// to perform tx virtqueue actions for the rx thread. That event client is in the VsockDevice struct
// shared between the two vsock threads.
pub(crate) fn vsock_tx_loop<M>(
    device: Arc<VsockDevice<M>>,
    transport_kind: TransportKind,
    evt_client: Option<EventClient>,
    _vm_ref: Option<VmRef>,
) -> Result<(), Error>
where
    M: VsockManager,
{
    debug!("starting vsock_tx_loop");

    let mut port_hrefs = device.create_tipc_ports(transport_kind);
    let mut timeout = Duration::MAX;
    let ten_secs = Duration::from_secs(10);
    let mut tx_buffer = vec![0u8; PAGE_SIZE].into_boxed_slice();
    // Vsock connection requests come in on the rx thread which signals the tx thread when it needs
    // to accept them. If the port name is expected to come in the first vsock data packet the tx
    // thread accepts immediately, otherwise it only accepts once the TIPC side is ready. The
    // deferred_accept Vec tracks the connections in the latter group for which we defer sending the
    // vsock accept until the TIPC side is up.
    let mut deferred_accept = Vec::new();
    // The TIPC side does not come up until after the call to ipc_port_connect_async_peer_id from
    // the rx thread. If the TIPC side comes up before the connection action enqueued by the rx
    // thread is handled by the tx thread, the connection is put int pending_accept and accepted
    // immediately once the enqueue action is handled.
    let mut pending_accept = Vec::new();

    // The vsock tx thread waits on a handle set so the rx thread uses several event sources to
    // signal different event clients. This function attaches an event client to the handle set to
    // avoid duplicating this below. Note that the returned HandleRef must not be dropped or the
    // handle will be detached and closed.
    let attach_event_client = |evt_client: &EventClient| {
        // SAFETY: The handle argument is in an EventClient so it must have been initialized by
        // a call to event_source_open which calls handle_init
        let mut evt_href = unsafe { HandleRef::new(evt_client.handle()) };
        evt_href.set_emask(!0);
        evt_href.set_id(0);
        evt_href.set_cookie(null_mut());
        device
            .handle_set
            .attach(&mut evt_href)
            .expect("unable to attach event client handle to handle set");
        evt_href
    };

    // Bind the attach_event_client results to locals to avoid immediately dropping the returned
    // `HandleRef`s. The evt_client argument passed in maybe `None` so we only call
    // attach_event_client in the case where it's `Some`. The tx_action_queue event client in the
    // shared VsockDevice struct is attached to the handle set unconditionally.
    let _evt_href = evt_client.as_ref().map(attach_event_client);
    let _tx_action_queue_evt_href = attach_event_client(&device.tx_action_queue.client);

    loop {
        let mut href = HandleRef::default();
        let mut ret = device.handle_set.handle_set_wait(&mut href, timeout);
        if ret == Err(LkError::ERR_NOT_FOUND) {
            // handle_set_wait returns ERR_NOT_FOUND if the handle_set is empty
            // but we can wait for it to become non-empty using handle_wait.
            // Once that that returns we have to call handle_set_wait again to
            // get the event we care about.
            ret = device.handle_set.handle_wait(&mut href.emask(), timeout);
            if ret != Err(LkError::ERR_TIMED_OUT) {
                info!("handle_wait on handle set returned: {ret:?}");
                continue;
            }
            // fall through to ret == ERR_TIMED_OUT case, then continue
        }
        if ret == Err(LkError::ERR_TIMED_OUT) {
            info!("tx inactive for {timeout:?} ms");
            timeout = Duration::MAX;
            device.print_stats();
            continue;
        }
        if let Err(e) = ret {
            warn!("handle_set_wait failed: {e}");
            thread::sleep(ten_secs);
            continue;
        }

        if let Some(ref evt_client) = &evt_client {
            if href.handle() == evt_client.handle() {
                debug!("stopping vsock_tx_loop");
                return Ok(());
            }
        };

        {
            // We use a while loop with an explicit local variable for the next entry instead of a
            // for loop to allow us to drop the lock while sending the credit update itself. Each
            // iteration then grabs and releases the lock again to pop more entries.
            let mut next = device.tx_action_queue.queue.lock().pop_front();
            while let Some(action) = next {
                match action.kind {
                    VsockTxActionKind::Accept(c) => {
                        // If the port name is in the first vsock data packet accept right away.
                        if get_port_name(action.metadata.local_port) == Some(c"") {
                            device.connection_manager.accept(c).unwrap();
                        } else {
                            // Otherwise check if the TIPC side has come up (in response to
                            // ipc_port_connect_async_peer_id). If it has then accept here,
                            // otherwise put it in the deferred_accept buffer for when the TIPC side
                            // is up.
                            let idx = pending_accept.iter().position(
                                |metadata: &VsockConnectionMetadata| {
                                    metadata.peer == action.metadata.peer
                                        && metadata.local_port == action.metadata.local_port
                                },
                            );
                            match idx {
                                Some(found_idx) => {
                                    pending_accept.swap_remove(found_idx);
                                    if let Err(e) = device.connection_manager.accept(c) {
                                        warn!("failed to accept connection {e:?}");
                                    }
                                }
                                None => deferred_accept.push((c, action.metadata)),
                            }
                        }
                    }
                    VsockTxActionKind::CreditUpdate => {
                        if let Err(e) = device
                            .connection_manager
                            .update_credit(action.metadata.peer, action.metadata.local_port)
                        {
                            warn!(
                                "failed to update credit for peer {:?}, local port {}: {:?}",
                                action.metadata.peer, action.metadata.local_port, e,
                            );
                        }
                    }
                    VsockTxActionKind::Reset(maybe_connection) => {
                        // We might have received a `Reset` from the peer after the
                        // other thread queued this; check here and skip the `force_close`
                        // call since then crate will just return an error.
                        let already_closed = maybe_connection.as_ref().is_some_and(|connection| {
                            connection.state.lock().status == VsockConnectionStatus::Closed
                        });
                        if !already_closed {
                            if let Err(e) = device
                                .connection_manager
                                .force_close(action.metadata.peer, action.metadata.local_port)
                            {
                                warn!(
                                    "failed to reset {:?}: {:?}, connection might be closed: {:?}",
                                    action.metadata.peer, action.metadata.local_port, e,
                                );
                            }

                            if let Some(connection) = maybe_connection {
                                if let Err(e) = vsock_connection_update(
                                    &device.connections,
                                    connection,
                                    ConnectionStateAction::Remove,
                                ) {
                                    warn!("failed to remove connection: {:?}", e);
                                }
                            }
                        }
                    }
                }
                next = device.tx_action_queue.queue.lock().pop_front();
            }
        }

        // Handle pending tx actions then continue to the next loop iteration which will call
        // handle_set_wait again. This means we need to decrement the handle refcount in this branch
        // since it skips the handle_decref at the end of the loop.
        // FIXME: Use cookie instead
        if href.handle() == device.tx_action_queue.client.handle() {
            if let Err(e) = device.tx_action_queue.client.notify_handled() {
                warn!("failed to notify tx action queue {:?}", e);
            }
            // SAFETY: The refcount was incremented by the handle_set_wait or handle_wait
            unsafe { href.handle_decref() };
            continue;
        }

        // If the handle returned by handle_set_wait was not for a tx action, check if it matches an
        // existing vsock connection and handle it based on the state of the TIPC side. If there is
        // no matching vsock connection the handle must belong to a TIPC server making an outgoing
        // connection which is handled at the bottom and in tipc_connect_vsock.
        let cookie = href.cookie();
        let _ = vsock_connection_lookup_cookie(&device.connections, cookie, |c| {
            let (connection_href_id, tipc_port_name) = {
                let mut state = c.state.lock();
                (state.href.id(), state.tipc_port_name().to_string())
            };
            if href.id() != connection_href_id {
                panic!(
                    "unexpected id {:?} != {:?} for connection {}",
                    href.id(),
                    connection_href_id,
                    tipc_port_name,
                );
            }

            if href.emask() & IPC_HANDLE_POLL_READY != 0 {
                let mut state = c.state.lock();
                assert_eq!(
                    state.status,
                    VsockConnectionStatus::TipcConnecting,
                    "got poll ready in unexpected status: {:?}",
                    state.status
                );
                info!("connected to {}, remote {:?}", tipc_port_name, c.metadata.peer.port);
                state.status = VsockConnectionStatus::Active;
                drop(state);

                // Send a status byte as the first message for ports that expect a TIPC port name in the
                // first message to signal a successful connection to the client.
                if get_port_name(c.metadata.local_port) == Some(c"") {
                    let buffer = [0u8];
                    let res = device.connection_manager.send(
                        c.metadata.peer,
                        c.metadata.local_port,
                        &buffer,
                    );
                    if res.is_err() {
                        warn!("failed to send connected status message");
                    }
                } else {
                    // Find the index of the vsock connection request with the metadata for the
                    // given channel handle. This may be in the list because the channel handle
                    // only exists after ipc_port_connect_async_peer_id is called and the latter
                    // only happens in response to receiving a vsock connection request. It may also
                    // not be in the deferred_accept list if the tx thread has not had a chance to
                    // handle the accept action enqueued by the rx thread. In that case the
                    // connection is added to the pending_accept buffer.
                    let idx = deferred_accept.iter().position(|(_req, metadata)| {
                        metadata.peer == c.metadata.peer
                            && metadata.local_port == c.metadata.local_port
                    });
                    match idx {
                        Some(found_idx) => {
                            // Get the connection out of the list. This doesn't necessarily preserve the
                            // order of the remaining elements, but they're all for distinct connections and
                            // it doesn't matter if those don't get processed in the order they were
                            // received.
                            let (c, _metadata) = deferred_accept.swap_remove(found_idx);
                            // TODO: report errors properly
                            device.connection_manager.accept(c).unwrap();
                        }
                        None => {
                            pending_accept.push(c.metadata);
                        }
                    }
                }
            }
            if href.emask() & IPC_HANDLE_POLL_MSG != 0 {
                // Print stats if we don't send any more packets for a while
                timeout = ACTIVE_TIMEOUT;
                // TODO: loop and read all messages?
                let mut msg_info = ipc_msg_info::default();

                let mut state = c.state.lock();
                // TODO: add more idiomatic Rust interface
                // SAFETY:
                // `state.href.handle` is a valid handle to a tipc channel.
                // `ipc_get_msg` can store a message descriptor in `msg_info`.
                let ret = unsafe { ipc_get_msg(state.href.handle(), &mut msg_info) };
                if ret == rust_support::Error::NO_ERROR.into() {
                    let mut iov: iovec_kern = tx_buffer.as_mut().into();
                    let mut msg = ipc_msg_kern::new(&mut iov);

                    // SAFETY:
                    // `state.href.handle` is a valid handle to a tipc channel.
                    // `msg_info` holds the results of a successful call to `ipc_get_msg`
                    // using the same handle.
                    let ret =
                        unsafe { ipc_read_msg(state.href.handle(), msg_info.id, 0, &mut msg) };

                    // SAFETY:
                    // `ipc_put_msg` was called with the same handle and msg_info arguments.
                    unsafe { ipc_put_msg(state.href.handle(), msg_info.id) };
                    if ret >= 0 && ret as usize == msg_info.len {
                        state.tx_count += 1;
                        state.tx_since_rx += 1;
                        state.rx_since_tx = 0;
                        drop(state);
                        let send_res = device.connection_manager.send(
                            c.metadata.peer,
                            c.metadata.local_port,
                            &tx_buffer[..msg_info.len],
                        );
                        match send_res {
                            Err(err) => {
                                if err == VirtioError::SocketDeviceError(SocketError::NotConnected)
                                {
                                    debug!(
                                        "failed to send {} bytes from {}. Connection closed",
                                        msg_info.len, tipc_port_name
                                    );
                                } else {
                                    // TODO: close connection instead
                                    panic!(
                                        "failed to send {} bytes from {}: {:?}",
                                        msg_info.len, tipc_port_name, err
                                    );
                                }
                            }
                            Ok(_) => {
                                debug!("sent {} bytes from {}", msg_info.len, tipc_port_name);
                            }
                        }
                    } else {
                        error!("ipc_read_msg failed: {ret}");
                    }
                }
            }
            if href.emask() & IPC_HANDLE_POLL_SEND_UNBLOCKED != 0 {
                let mut state = c.state.lock();
                assert_eq!(state.status, VsockConnectionStatus::TipcSendBlocked);
                assert_ne!(state.rx_pending, 0);

                debug!("tipc connection unblocked {}", tipc_port_name);

                if let Err(e) = state.tipc_try_send() {
                    error!("failed to send pending message to {}: {e:?}", tipc_port_name);
                }
            }
            if href.emask() & IPC_HANDLE_POLL_HUP != 0 {
                // Print stats if we don't send any more packets for a while
                timeout = ACTIVE_TIMEOUT;
                info!("got hup");
                debug!(
                    "shut down connection {}, {:?}, {:?}",
                    tipc_port_name, c.metadata.peer, c.metadata.local_port
                );
                let res =
                    device.connection_manager.shutdown(c.metadata.peer, c.metadata.local_port);
                if let Err(e) = res {
                    warn!("failed to send shutdown command, connection removed? {e}");
                } else {
                    return ConnectionStateAction::Close;
                }
            }
            ConnectionStateAction::None
        })
        .inspect_err(|_| {
            if let Some(idx) =
                port_hrefs.iter_mut().position(|phref| phref.handle() == href.handle())
            {
                if href.emask() & IPC_HANDLE_POLL_READY != 0 {
                    if let Err(e) =
                        device.tipc_connect_vsock(&TIPC_TO_VSOCK_MAPPINGS[idx], &mut href)
                    {
                        error!("failed to accept tipc connection {e:?})");
                    }
                } else if href.emask() != 0 {
                    warn!("unexpected port emask {:x}", href.emask());
                }
                return;
            }

            warn!("got event for non-existent remote {}, was it closed?", href.id());
        });
        // SAFETY: The refcount was incremented by the handle_set_wait or handle_wait
        unsafe { href.handle_decref() };
    }
}

impl<M: VsockManager> Drop for VsockDevice<M> {
    fn drop(&mut self) {
        debug!("dropped VsockDevice");
        // On trusty builds that do not grab another refcount to self.vsock_drop this will signal
        // the LK event then immediately free the VsockDevice, freeing the event and calling
        // event_destroy in the process. Builds that do grab another refcount signal it, free the
        // VsockDevice here but the keep the event around until all references are dropped.
        self.vsock_drop.signal();
    }
}

pub(crate) fn vsock_init<T: Transport + 'static + Send, H: Hal + 'static>(
    driver: VirtIOSocket<H, T, MutexFactory, 4096>,
    transport_kind: TransportKind,
    _irq_vector: Option<u32>, /* only used on aarch64 and x86_64 */
) -> Result<(), Error> {
    let manager =
        VsockConnectionManager::<_, _, MutexFactory, 4096>::new_with_capacity(driver, 4096);
    let device_for_rx = Arc::new(VsockDevice::new(manager, transport_kind));
    let device_for_tx = device_for_rx.clone();

    // In some builds, stack overflows can occur on both threads when using 8k stacks
    let stack_size = 12288usize;
    Builder::new()
        .name(c"virtio_vsock_rx")
        .priority(Priority::HIGH)
        .stack_size(stack_size)
        .spawn(move || {
            // Register interrupt handler when using PCI transport
            #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
            let device_for_rx_ptr = if let Some(vector) = _irq_vector {
                assert!(transport_kind.signals_rx_event());
                let device_for_rx_ptr = Arc::<VsockDevice<_>>::into_raw(device_for_rx.clone());

                // SAFETY:
                // 1. **Validity**:
                //    - `device_for_rx_ptr` is a valid, initialized pointer obtained
                //    from `Arc::into_raw`.
                //    - The `VsockDevice` pointee is ready to acknowledge interrupts.
                //    - `vector` will be validated by callee; invalid values cause panics.
                //
                // 2. **Lifetime**: The `VsockDevice` is guaranteed to outlive all interrupt
                //    handler executions because:
                //    - We have transferred ownership to the raw pointer (via `into_raw`).
                //    - We do not reclaim ownership (via `from_raw`) until *after* the
                //      interrupt is masked and deregistered at the end of this block.
                //
                // 3. **Concurrency**:
                //    - The `vsock_pci_interrupt` handler only accesses `connection_manager`
                //      to perform a read-to-clear MMIO operation in `ack_interrupt` which
                //      does not thouch any Rust-managed memory that could be accessed by the
                //      rx/tx threads.
                //    - The `vsock_rx_loop` (running on this thread) retains an `Arc` to the
                //      same device, but it does not reconfigure the device hardware or
                //      invalidate the MMIO mappings while this handler is registered.
                unsafe {
                    rust_support::interrupt::register_int_handler(
                        vector,
                        Some(vsock_pci_interrupt),
                        device_for_rx_ptr as *mut core::ffi::c_void,
                    );
                }

                // SAFETY:
                // - `vector` was validated by preceding call to `register_int_handler`.
                // - a valid interrupt handler and interrupt handler argument has been
                //   registered for this `vector`.
                let res = unsafe { rust_support::interrupt::unmask_interrupt(vector) };
                if res != LkError::NO_ERROR.into() {
                    panic!("Failed to unmask interrupt vector({vector}): {res}");
                }

                Some(device_for_rx_ptr)
            } else {
                None
            };

            let res = vsock_rx_loop(device_for_rx, transport_kind, None)
                .inspect_err(|err| error!("vsock_rx_loop returned {err:?}"))
                .err()
                .unwrap_or(LkError::NO_ERROR.into())
                .into_c();

            // If we installed an interrupt handler, de-register it to remove
            // the pointer to the `VsockDevice` used as the handler argument.
            #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
            if let Some(vector) = _irq_vector {
                // SAFETY:
                // - `vector` was validated by preceding call to `register_int_handler`.
                // - interrupts for this `vector` were previously unmasked
                let res = unsafe { rust_support::interrupt::mask_interrupt(vector) };
                if res != LkError::NO_ERROR.into() {
                    panic!("Failed to mask interrupt vector({vector}): {res}");
                }

                // De-register interrupt handler
                //
                // SAFETY:
                // - `vector` was validated by preceding call to `register_int_handler`.
                // - interrupts masked for `vector`
                // - None is a valid value for handler
                // - A null-ptr is a valid value for handler arg
                unsafe {
                    rust_support::interrupt::register_int_handler(vector, None, ptr::null_mut());
                }

                let device_for_rx_ptr = device_for_rx_ptr.unwrap();

                // SAFETY:
                // - `device_for_rx_ptr` was returned by `Arc<...>::into_raw`
                // - `device_for_rx_ptr` points to memory allocated by global allocator
                //   and has the expected size and alignment for this operation.
                // - The handler has been deregistered (see above), so no concurrent
                //   handler access can occur if the `Arc` drops the `VsockDevice`.
                let _ = unsafe { Arc::<VsockDevice<_>>::from_raw(device_for_rx_ptr) };
            }

            res
        })
        .map_err(|e| LkError::from_lk(e).unwrap_err())?;

    Builder::new()
        .name(c"virtio_vsock_tx")
        .priority(Priority::HIGH)
        .stack_size(stack_size)
        .spawn(move || {
            vsock_tx_loop(device_for_tx, transport_kind, None, None)
                .inspect_err(|err| error!("vsock_tx_loop returned {err:?}"))
                .err()
                .unwrap_or(LkError::NO_ERROR.into())
                .into_c()
        })
        .map_err(|e| LkError::from_lk(e).unwrap_err())?;

    Ok(())
}
