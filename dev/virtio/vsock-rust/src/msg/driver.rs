/*
 * Copyright (c) 2025 Google Inc. All rights reserved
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

use crate::msg::driver::hal::MsgHal;
use crate::msg::driver::requests::{VirtioMsgReq, VirtioMsgResp};
use crate::msg::driver::transport::FFAMsgTransport;
use crate::msg::VIRTIO_MSG_FFA_UUID;
#[cfg(feature = "virtio_msg_min_spec_version_alp0")]
use crate::sys::VIRTIO_MSG_FFA_RESULT_OK;
use crate::sys::{
    bus_ffa_version_resp as BusFFAVersionResp, get_device_info_resp as GetDeviceInfoResp,
};
#[cfg(feature = "virtio_msg_min_spec_version_dev2")]
use crate::sys::{VIRTIO_MSG_FFA_BUS_VERSION_1_0, VIRTIO_MSG_REVISION_1};
use crate::vsock::{MutexFactory, TransportKind, VsockDevice, VsockRxEvent};
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use arm_ffa::{
    is_receiving_notifications_supported, msg_send_direct_req2, partition_info_get_count,
    partition_info_get_desc, subscribe_notification, unsubscribe_notification, BitNumber,
    FFAInitState,
};
use core::ffi::c_uint;
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicU32, Ordering};
use lazy_static::lazy_static;
use log::{debug, error, info, trace, warn};
use region_alloc::RegionAllocator;
use rust_support::init::lk_init_level;
use rust_support::mmu::{ArchMmuFlags, PAGE_SIZE};
use rust_support::status_t;
use rust_support::sync::Mutex;
use rust_support::thread;
use rust_support::thread::Priority;
use rust_support::{Error as LkError, LK_INIT_HOOK};
use virtio_drivers_and_devices::device::socket::{VirtIOSocket, VsockConnectionManager};
use virtio_drivers_and_devices::transport::DeviceType;
use virtio_drivers_and_devices::{BufferDirection, PhysAddr};

mod hal;
mod requests;
mod transport;

type Result<T> = core::result::Result<T, LkError>;
type DeviceId = u16;

#[cfg(feature = "virtio_msg_min_spec_version_alp0")]
#[derive(Debug, PartialEq, Eq, Copy, Clone)]
enum EventDelivery {
    Polling,
    Notifications(usize),
}

// RECEIVER_ID is an FFA ID so it's only 16 bits, but we use the upper 16 bits as a sentinel to
// ensure it's been validated.
static RECEIVER_ID: AtomicU32 = AtomicU32::new(u32::MAX);

lazy_static! {
    static ref NEXT_MSG_TOKEN: Mutex<u16> = Mutex::new(1);
}

lazy_static! {
    static ref RX_LOOP_EVENTS: Mutex<BTreeMap<DeviceId, Arc<VsockRxEvent>>> =
        Mutex::new(BTreeMap::new());
}

fn get_receiver_id() -> u16 {
    let receiver_id = RECEIVER_ID.load(Ordering::Relaxed);
    // u32::MAX is the initial sentinel value, but any valid value will fit in a u16
    receiver_id.try_into().expect("RECEIVER_ID has not been initialized")
}

// An arbitrary and easily identifiable area id which the main heap will always use. Once the
// virtio-msg driver supports allocating memory on demand the other shared memory regions must make
// sure to not use this area id.
const INITIAL_AREA_ID: u16 = 0x001E;

// This shared memory area contains the virtqueues so it cannot be unshared/deallocate until the
// driver is torn down.
lazy_static! {
    static ref MAIN_HEAP: Mutex<SharedHeap> = Mutex::new(SharedHeap::new());
}

const VIRTIO_MSG_SHARED_MEMORY_SIZE: usize = {
    let env_var = env!("VSOCK_VIRTIO_MSG_SHARED_MEMORY_SIZE");
    let mem_size = match usize::from_str_radix(env_var, 10) {
        Ok(num_vms) => num_vms,
        Err(_) => panic!("could not convert VSOCK_VIRTIO_MSG_SHARED_MEMORY_SIZE to usize"),
    };
    let page_size = PAGE_SIZE as usize;
    // Round up the size to a multiple of the page size
    let num_pages = mem_size.div_ceil(page_size);
    if num_pages < 14 {
        panic!("VSOCK_VIRTIO_MSG_SHARED_MEMORY_SIZE should be at least 14 pages");
    }
    num_pages * page_size
};

struct SharedHeap {
    paddr: PhysAddr,
    vaddr: usize,
    allocator: Option<RegionAllocator>,
}

impl SharedHeap {
    const fn new() -> Self {
        Self { paddr: 0, vaddr: 0, allocator: None }
    }

    fn init(&mut self, heap_size: usize, area_id: u16) -> Result<()> {
        if self.allocator.is_some() {
            return Err(LkError::ERR_ALREADY_STARTED);
        }
        let num_pages = heap_size / PAGE_SIZE as usize;
        if !heap_size.is_multiple_of(PAGE_SIZE as usize) {
            return Err(LkError::ERR_INVALID_ARGS);
        }
        // Call the Trusty-specific DMA allocation function to pre-allocate memory which can be
        // shared over FFA. The returned `SharedHeap` will then allocate out of this memory region
        // to implement the virtio `Hal` trait's `dma_alloc` method. When pointers into this shared
        // heap are created it's only for the virtqueues and descriptor buffers which synchronize
        // accesses on both sides according to the virtio spec. We also prevent a situation where
        // the other side can trigger UB in rust by always copying data into and out of the shared
        // memory region instead of creating references directly to it.
        //
        // Do not use the restricted DMA pools because those are shared with the host.
        let (paddr, vaddr) = crate::hal::dma_alloc(num_pages, BufferDirection::Both, false);
        let vaddr = vaddr.as_ptr().addr();
        let arch_mmu_flags = ArchMmuFlags::PERM_NO_EXECUTE;
        // SAFETY: This memory came from `vmm_alloc_contiguous` with the same arch_mmu_flags
        // (NO_EXECUTE) used below so it's safe to share with another FFA endpoint.
        let ffa_handle = unsafe {
            arm_ffa::mem_share_kernel_buffer(get_receiver_id(), paddr, num_pages, arch_mmu_flags)?
        };
        let req =
            VirtioMsgReq::new_bus_area_share(area_id, ffa_handle.get(), num_pages, arch_mmu_flags);
        send_virtio_msg_request(req)?;

        let allocator = RegionAllocator::try_new(paddr..paddr + heap_size)?;

        self.paddr = paddr;
        self.vaddr = vaddr;
        self.allocator = Some(allocator);
        Ok(())
    }
}

fn init_receiver_id() -> Result<u16> {
    let num_desc = partition_info_get_count(VIRTIO_MSG_FFA_UUID).inspect_err(|e| {
        error!("arm_ffa_partition_info_get_count failed with {e:?}");
    })?;
    if num_desc != 1 {
        error!(
                "arm_ffa_partition_info_get_count: expected 1 partition descriptor, received {num_desc:?}"
            );
        return Err(LkError::ERR_GENERIC);
    }

    let mut desc = [MaybeUninit::uninit()];
    let mut desc_iter =
        partition_info_get_desc(VIRTIO_MSG_FFA_UUID, &mut desc).inspect_err(|e| {
            error!("arm_ffa_partition_info_get_desc failed with {e:?}");
        })?;
    let receiver_id = match desc_iter.next() {
        Some(init_desc) => init_desc.partition_id,
        None => {
            error!("arm_ffa_partition_info_get_desc did not return any descriptors");
            return Err(LkError::ERR_GENERIC);
        }
    };
    RECEIVER_ID.store(u32::from(receiver_id), Ordering::Relaxed);
    Ok(receiver_id)
}

fn send_virtio_msg_request(req: VirtioMsgReq) -> Result<VirtioMsgResp> {
    let receiver_id = get_receiver_id();
    let resp =
        msg_send_direct_req2(VIRTIO_MSG_FFA_UUID, receiver_id, req.get_buf()).inspect_err(|e| {
            warn!("msg_send_direct_req2 failed {e:?}");
        })?;
    VirtioMsgResp::new(resp.params)
}

#[cfg(feature = "virtio_msg_min_spec_version_dev2")]
fn negotiate_version() -> Result<BusFFAVersionResp> {
    let driver_version = VIRTIO_MSG_FFA_BUS_VERSION_1_0;
    let vmsg_revision = VIRTIO_MSG_REVISION_1;
    /* FEATURE_DIRECT_MSG_TX_SUPP is hard-coded since that's the only thing Trusty supports */
    let req =
        VirtioMsgReq::new_bus_ffa_version(driver_version, vmsg_revision, 1 /* num_shm */);
    let resp = send_virtio_msg_request(req)?;
    resp.read_bus_ffa_version()
}

#[cfg(feature = "virtio_msg_min_spec_version_alp0")]
fn negotiate_version() -> Result<BusFFAVersionResp> {
    /* Request the device's highest supported FF-A bus version and transport revision */
    let req = VirtioMsgReq::new_bus_ffa_version(0, 0, 0);
    let resp = send_virtio_msg_request(req)?;
    let device_resp = resp.read_bus_ffa_version()?;
    let major_version = device_resp.bus_version >> 16;
    let minor_version = device_resp.bus_version & 0xFFFF;
    /* Use fake version 0.1 for ALP0 since it may be incompatible with the finalized version 1.0 */
    if major_version != 0 || minor_version != 1 || device_resp.transport_revision != 1 {
        return Err(LkError::ERR_INVALID_ARGS);
    }
    let req = VirtioMsgReq::new_bus_ffa_version(
        major_version.try_into().unwrap(),
        minor_version.try_into().unwrap(),
        device_resp.transport_revision,
    );
    let resp = send_virtio_msg_request(req)?;
    resp.read_bus_ffa_version()
}

// Enumerate devices and return a Vec with the IDs of the devices available.
fn enumerate_devices() -> Result<Vec<DeviceId>> {
    let mut device_ids = Vec::new();
    debug!("enumerating virtio-msg devices");
    // virtio-msg spec 4.4.7.1: The offset and number of device numbers requested MUST be
    // multiples of 8.
    // This driver implementation requests 8 devices at a time.
    let num_req_devices = 8;
    let mut next_bitmap_offset = 0;

    // The next_offset resp field is a u16 which should increase on every iteration or go to zero.
    // That ensures that this loop will terminate after a fixed amount of time.
    loop {
        let current_bitmap_offset = next_bitmap_offset;
        // Send the BUS_MSG_GET_DEVICES request with bitmap offset = 0 or the value specified by the
        // response in the previous iteration
        let req = VirtioMsgReq::new_bus_get_devices(current_bitmap_offset, num_req_devices);
        let resp = send_virtio_msg_request(req)?;
        let (get_devices_resp, bitmap) = resp.read_bus_get_devices()?;

        let num_devices = get_devices_resp.num;
        if usize::from(num_devices) != bitmap.len() * 8 {
            debug!(
                "virtio-msg GET_DEVICES returned wrong bitmap for num_devices ({num_devices:?})"
            );
            return Err(LkError::ERR_INVALID_ARGS);
        }

        // virtio-msg spec 4.4.7.1: The next offset MUST also be a multiple of 8.
        let next_is_multiple_of_8 = get_devices_resp.next_offset % 8 == 0;

        let next_increased = get_devices_resp.next_offset > current_bitmap_offset;

        if !next_is_multiple_of_8 || (get_devices_resp.next_offset != 0 && !next_increased) {
            let bad_next_offset = get_devices_resp.next_offset;
            debug!("virtio-msg GET_DEVICES returned invalid next_offset {bad_next_offset:?}");
            return Err(LkError::ERR_INVALID_ARGS);
        }

        for bit in 0..get_devices_resp.num {
            let mask = 1 << bit;
            let idx = usize::from(bit / 8);
            let dev_avail = (bitmap[idx] & mask) != 0;
            if dev_avail {
                device_ids.push(bit + current_bitmap_offset);
            }
        }

        next_bitmap_offset = get_devices_resp.next_offset;
        if next_bitmap_offset == 0 {
            break;
        }
    }

    Ok(device_ids)
}

#[cfg(feature = "virtio_msg_min_spec_version_alp0")]
fn configure_ffa_bus() -> Result<EventDelivery> {
    // Try using notification-assisted polling if the VM can use the FFA notification ABIs.
    // Otherwise just configure it to use regular polling.
    let mut method = if is_receiving_notifications_supported() {
        let notification_bit = subscribe_notification(get_receiver_id(), ffa_notification_callback);

        // If the driver fails to subscribe to notifications fall back to polling
        match notification_bit {
            Ok(bit) => EventDelivery::Notifications(bit),
            Err(_) => EventDelivery::Polling,
        }
    } else {
        EventDelivery::Polling
    };

    // Try configuring the device bus. This bails out only if sending the FFA direct message fails
    // unexpectedly or the FFA_BUS_EVENT_CONFIGURE response is malformed. If the device bus does not
    // accept notification-assisted polling the driver tries again with regular polling
    let req = VirtioMsgReq::new_bus_event_configure(method);
    let mut resp = send_virtio_msg_request(req)?.read_bus_event_configure()?;

    // If device bus configuration failed fall back to regular polling
    if u32::from(resp.result) != VIRTIO_MSG_FFA_RESULT_OK {
        if let EventDelivery::Notifications(bit) = method {
            // First unsubscribe the driver from notifications
            unsubscribe_notification(get_receiver_id(), bit).unwrap();

            // Then try configuring the device bus again
            method = EventDelivery::Polling;
            let req = VirtioMsgReq::new_bus_event_configure(method);
            resp = send_virtio_msg_request(req)?.read_bus_event_configure()?;
        }
    }

    if u32::from(resp.result) != VIRTIO_MSG_FFA_RESULT_OK {
        return Err(LkError::ERR_NOT_CONFIGURED);
    }
    Ok(method)
}

extern "C" fn ffa_notification_callback(_notification_bit: BitNumber) -> status_t {
    trace!("received FFA notification for virtio-msg driver");
    loop {
        // Sends a VIRTIO_MSG_EVENT_POLL request to check event messages
        let req = VirtioMsgReq::new_bus_event_poll();
        let resp = send_virtio_msg_request(req)
            .expect("received malformed VIRTIO_MSG_EVENT_POLL response");

        const RX_QUEUE_IDX: u32 = 0;
        if let Ok((dev_id, virtio_evt)) = resp.read_bus_event_poll() {
            trace!("received VIRTIO_MSG_USED_EVENT for device ID {dev_id:?}");
            match virtio_evt.index {
                RX_QUEUE_IDX => {
                    match RX_LOOP_EVENTS.lock().get(&dev_id) {
                        Some(rx_loop_event) => {
                            trace!("signaling vsock rx loop for device ID {dev_id:?}");
                            rx_loop_event.signal(VsockRxEvent::QUEUE_EVENT);
                        }
                        None => {
                            info!("ignoring VIRTIO_MSG_USED_EVENT for non-existent device ID {dev_id:?}");
                        }
                    }
                }
                other_queues => {
                    info!("ignoring VIRTIO_MSG_USED_EVENT for virtqueue {other_queues:?}");
                }
            }
        } else {
            return 0;
        };
    }
}

fn get_device_info(dev_id: u16) -> Result<GetDeviceInfoResp> {
    let req = VirtioMsgReq::new_get_device_info(dev_id);
    let resp = send_virtio_msg_request(req)?;
    resp.read_get_device_info()
}

fn driver_init() -> Result<()> {
    match arm_ffa::get_init_state() {
        FFAInitState::InitFailed => {
            // FFA init hook failed so log that the vsock driver is not enabled and continue booting
            info!("disabling virtio-msg vsock driver (FFA init failed)");
            return Ok(());
        }
        FFAInitState::Uninit => {
            error!("virtio-msg vsock driver hook ran before ARM FFA hook");
            return Err(LkError::ERR_NOT_CONFIGURED);
        }
        FFAInitState::InitSuccess { major_version: 1, minor_version } if minor_version >= 2 => {
            // If FFA 1.x where x >= 2 was negotiated continue driver init
        }
        FFAInitState::InitSuccess { major_version, minor_version } => {
            info!(
                "disabling virtio-msg vsock driver (FFA version {:?}.{:?} unsupported)",
                major_version, minor_version
            );
            return Ok(());
        }
    }

    // Call FFA_PARTITION_INFO_GET to get the FFA ID for the partition with the virtio-msg device
    let ffa_id = match init_receiver_id() {
        Ok(id) => id,
        Err(_) => {
            warn!("disabling vsock driver (did not find Secure Partition with virtio-msg UUID)");
            return Ok(());
        }
    };

    let negotiate_resp = negotiate_version().inspect_err(|e| {
        error!("virtio-msg version request failed with {e}");
    })?;
    debug!("received {negotiate_resp:?} as response to virtio-msg version request");
    MAIN_HEAP.lock().init(VIRTIO_MSG_SHARED_MEMORY_SIZE, INITIAL_AREA_ID)?;

    let device_ids = enumerate_devices()?;
    if device_ids.is_empty() {
        warn!("no virtio-msg devices found");
    }
    // Configure the event delivery mechanism as described in ARM's virtio-msg-ffa spec section 2.5.
    // FFA_BUS_MSG_EVENT_CONFIGURE request/response structs were not bindgen'ed headers for DEV2
    // spec so this is only supported for ALP0 and newer.
    #[cfg(feature = "virtio_msg_min_spec_version_alp0")]
    let use_polling = match configure_ffa_bus()? {
        EventDelivery::Notifications(_) => false,
        EventDelivery::Polling => true,
    };
    #[cfg(feature = "virtio_msg_min_spec_version_dev2")]
    let use_polling = true;

    // Go through all the devices on the virtio-msg bus and initialize the vsock devices
    for dev_id in device_ids {
        debug!("getting info for device #{dev_id:?}");
        let dev_info_resp = get_device_info(dev_id)?;
        debug!("get_device_info returned {dev_info_resp:?}");

        let dev_ty = dev_info_resp.device_id;
        if dev_ty != DeviceType::Socket as u32 {
            // Non vsock virtio-msg devices are not currently expected but should just be ignored
            info!("ignoring unexpected non-vsock virtio-msg device with type {dev_ty:?}");
            continue;
        }
        // Since virtio-driver Transport trait doesn't allow specifying a device ID we need to
        // create a FFAMsgTransport for each vsock device
        let transport = FFAMsgTransport::new(dev_id);
        // Use page sized buffers for the rx virtqueue
        let driver: VirtIOSocket<MsgHal, FFAMsgTransport, MutexFactory, { PAGE_SIZE as usize }> =
            VirtIOSocket::new(transport).map_err(|e| {
                error!("could not create VirtIOSocket {e:?}");
                LkError::ERR_GENERIC
            })?;
        let transport_kind = TransportKind::DriverFFAMsg(ffa_id);
        let manager = VsockConnectionManager::new_with_capacity(driver, 4096);
        let device_for_rx = Arc::new(VsockDevice::new(manager, transport_kind));
        let device_for_tx = device_for_rx.clone();
        if !use_polling {
            let rx_loop_event = device_for_rx.get_vsock_rx_event();
            RX_LOOP_EVENTS.lock().insert(dev_id, rx_loop_event);
        }

        // In some builds, stack overflows can occur on both threads when using 4k stacks
        let stack_size = 8192usize;
        thread::Builder::new()
            .name(c"virtio_vsock_rx")
            .priority(Priority::HIGH)
            .stack_size(stack_size)
            .spawn(move || {
                let ret =
                    crate::vsock::vsock_rx_loop(device_for_rx, transport_kind, None, use_polling);
                error!("vsock_rx_loop returned {ret:?}");
                ret.err().unwrap_or(LkError::NO_ERROR.into()).into_c()
            })
            .expect("Failed to spawn thread for virtio_vsock_rx loop");

        thread::Builder::new()
            .name(c"virtio_vsock_tx")
            .priority(Priority::HIGH)
            .stack_size(stack_size)
            .spawn(move || {
                let ret = crate::vsock::vsock_tx_loop(device_for_tx, transport_kind, None, None);
                error!("vsock_tx_loop returned {ret:?}");
                ret.err().unwrap_or(LkError::NO_ERROR.into()).into_c()
            })
            .expect("Failed to spawn thread for virtio_vsock_tx loop");
    }

    Ok(())
}

extern "C" fn virtio_msg_driver_init_func(_: c_uint) {
    debug!("initializing virtio-msg vsock driver...");
    if driver_init().is_err() {
        panic!("failed to initialize virtio-msg vsock driver");
    };
}

LK_INIT_HOOK!(
    virtio_msg_driver_init,
    virtio_msg_driver_init_func,
    lk_init_level::LK_INIT_LEVEL_PLATFORM
);
