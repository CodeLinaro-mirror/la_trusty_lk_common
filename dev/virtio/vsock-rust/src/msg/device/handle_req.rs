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

use crate::msg::device::VirtQueue;
use crate::msg::device::VirtioMsgDevice;
use crate::msg::device::VirtioMsgPayload;
use crate::msg::device::VirtioMsgReq;
use crate::msg::device::VirtioMsgResp;
use crate::msg::device::TRANSPORT;
use crate::msg::BusAddress;
use crate::msg::MAX_NUM_SHM;
use crate::sys;
use crate::sys::{
    VIRTIO_CONFIG_S_ACKNOWLEDGE, VIRTIO_CONFIG_S_DRIVER, VIRTIO_CONFIG_S_DRIVER_OK,
    VIRTIO_CONFIG_S_FAILED, VIRTIO_CONFIG_S_FEATURES_OK, VIRTIO_MSG_FFA_FEATURE_DIRECT_MSG_RX_SUPP,
};
#[cfg(feature = "virtio_msg_min_spec_version_dev2")]
use crate::sys::{
    VIRTIO_MSG_FFA_BUS_VERSION_1_0, VIRTIO_MSG_FFA_FEATURE_DIRECT_MSG_TX_SUPP,
    VIRTIO_MSG_REVISION_1,
};
#[cfg(feature = "virtio_msg_min_spec_version_alp0")]
use crate::sys::{
    VIRTIO_MSG_FFA_EVENT_DELIVERY_TYPE_NOTIF, VIRTIO_MSG_FFA_EVENT_DELIVERY_TYPE_POLL,
};
use crate::vsock::VsockRxEvent;
use crate::FFAClientId;
use arm_ffa::{is_sending_notifications_supported, ARM_FFA_MSG_EXTENDED_ARGS_COUNT};
use core::sync::atomic::Ordering;
use log::debug;
use log::error;
use log::trace;
use log::warn;
use rust_support::status_t;
use rust_support::Error as LkError;
use virtio_drivers_and_devices::transport::DeviceType;

#[cfg(feature = "virtio_msg_min_spec_version_dev2")]
fn handle_version_request(req: sys::bus_ffa_version, resp: VirtioMsgResp) {
    const DEVICE_FFA_BUS_VERSION: u32 = VIRTIO_MSG_FFA_BUS_VERSION_1_0;
    let req_driver_version = req.driver_version;
    let resp_device_version = match req_driver_version {
        0..DEVICE_FFA_BUS_VERSION => {
            debug!("requested virtio-msg version not supported {:?}", req_driver_version);
            None
        }
        DEVICE_FFA_BUS_VERSION => {
            // Return the exact version in the request in case the device supports a
            // range of versions in the future.
            Some(req_driver_version)
        }
        _higher_versions => Some(DEVICE_FFA_BUS_VERSION),
    };

    const DEVICE_VIRTIO_MSG_REVISION: u32 = VIRTIO_MSG_REVISION_1;
    let req_driver_revision = req.vmsg_revision;
    let resp_device_revision = match req_driver_revision {
        0..DEVICE_VIRTIO_MSG_REVISION => {
            debug!("requested virtio-msg revision not supported {:?}", req_driver_revision);
            None
        }
        DEVICE_VIRTIO_MSG_REVISION => {
            // Return the exact revision in the request in case the device supports a
            // range of revisions in the future.
            Some(req_driver_revision)
        }
        _higher_revisions => Some(DEVICE_VIRTIO_MSG_REVISION),
    };

    let req_features = req.features;
    if req_features & VIRTIO_MSG_FFA_FEATURE_DIRECT_MSG_TX_SUPP == 0 {
        debug!("requested virtio-msg features don't include direct TX {:x?}", req_features);
    };
    let resp_features = VIRTIO_MSG_FFA_FEATURE_DIRECT_MSG_RX_SUPP;
    resp.write_bus_ffa_version(
        resp_device_version.unwrap_or(0),
        resp_device_revision.unwrap_or(0),
        resp_features,
    );
}

#[cfg(feature = "virtio_msg_min_spec_version_alp0")]
fn handle_version_request(req: sys::bus_ffa_version, resp: VirtioMsgResp) {
    /* Use fake version 0.1 for ALP0 since it may be incompatible with the finalized version 1.0 */
    const CURRENT_MAJOR_VERSION: u16 = 0;
    const CURRENT_MINOR_VERSION: u16 = 1;
    const CURRENT_TRANSPORT_REVISION: u32 = 1;
    const SUPPORTED_BUS_FEATURES: u32 = VIRTIO_MSG_FFA_FEATURE_DIRECT_MSG_RX_SUPP;

    if req.bus_version == 0 && req.transport_revision == 0 {
        resp.write_bus_ffa_version(
            CURRENT_MAJOR_VERSION,
            CURRENT_MINOR_VERSION,
            CURRENT_TRANSPORT_REVISION,
            SUPPORTED_BUS_FEATURES,
        );
        return;
    }

    let req_major_version = req.bus_version >> 16;
    let req_minor_version = req.bus_version & 0xFFFF;
    if req_major_version == u32::from(CURRENT_MAJOR_VERSION)
        && req_minor_version == u32::from(CURRENT_MINOR_VERSION)
        && req.transport_revision == CURRENT_TRANSPORT_REVISION
    {
        resp.write_bus_ffa_version(
            req_major_version.try_into().unwrap(),
            req_minor_version.try_into().unwrap(),
            req.transport_revision,
            SUPPORTED_BUS_FEATURES,
        );
        return;
    }
    resp.write_bus_ffa_version(0, 0, 0, 0);
}

impl VirtioMsgDevice {
    /// Handles a virtio-msg request in a u64 array and writes the response back to the same array.
    fn handle_req(
        &self,
        buf_ref: &mut [u64; ARM_FFA_MSG_EXTENDED_ARGS_COUNT],
    ) -> Result<(), LkError> {
        let dev_id = sys::virtio_msg::from_bytes(buf_ref).dev_id;
        // Pass ownership of the `buf_ref` argument to a `VirtioMsgReq` to reinterpret the array as
        // a virtio-msg request
        let req = VirtioMsgReq::parse(buf_ref)?;
        // The dev_id field is not used for bus messages (i.e. FFA-specific requests) so we should
        // not do this check in that case. Trusty currently only emulates one virtio-msg device for
        // each VM so this ID should always be 0.
        if !req.is_bus_msg() && dev_id != 0 {
            error!("invalid dev_id field {dev_id:x?} in virtio-msg request");
            return Err(LkError::ERR_INVALID_ARGS);
        }

        const VIRTIO_VSOCK_F_STREAM: u64 = 0;
        const VIRTIO_F_VERSION_1: u64 = 32;
        const VIRTIO_F_ACCESS_PLATFORM: u64 = 33;

        const SUPPORTED_VIRTIO_FEATURES: u64 = (1 << VIRTIO_VSOCK_F_STREAM)
            | (1 << VIRTIO_F_VERSION_1)
            | (1 << VIRTIO_F_ACCESS_PLATFORM);

        const TX_QUEUE_IDX: u32 = 1;

        // Create a copy of the request payload. The enum variant determines what kind of request it is
        let req_payload = req.get_msg_payload();
        // Passes ownership of the `buf_ref` argument to a `VirtioMsgResp` to reinterpret the array
        // as a virtio-msg response which will be filled in depending on how we handle the request
        let resp = VirtioMsgResp::new(req);
        match req_payload {
            VirtioMsgPayload::BusFFAVersion(req) => {
                handle_version_request(req, resp);
            }
            #[cfg(feature = "virtio_msg_min_spec_version_alp0")]
            VirtioMsgPayload::BusFFAEventConfigure(req) => {
                let delivery_ty = u32::from(req.type_);

                let mut use_notifications = delivery_ty == VIRTIO_MSG_FFA_EVENT_DELIVERY_TYPE_NOTIF
                    && is_sending_notifications_supported();
                let use_polling = delivery_ty == VIRTIO_MSG_FFA_EVENT_DELIVERY_TYPE_POLL;

                // Trusty's arm_ffa module only supports a 64-bit bitmap
                if use_notifications && req.notify_id < 64 {
                    self.ffa_notification_bit.store(u32::from(req.notify_id), Ordering::Relaxed);
                } else {
                    let notification_id = req.notify_id;
                    debug!(
                        "virtio-msg bus does not support notification IDs larger than 64: {notification_id:?}"
                    );
                    use_notifications = false;
                };

                let success = use_notifications || use_polling;
                resp.write_bus_ffa_event_configure(success);
            }
            VirtioMsgPayload::BusGetDevices(req) => {
                let next_offset = 0;
                let device_bitmap: u8 = if req.offset == 0 {
                    // Only one vsock device per VM is currently supported.
                    0b1
                } else {
                    let offset = req.offset;
                    warn!(
                        "unexpected virtio-msg bus_get_devices request with offset: {:?}",
                        offset
                    );
                    0b0
                };
                resp.write_bus_get_devices(next_offset, device_bitmap);
            }
            VirtioMsgPayload::GetDeviceInfo => {
                debug!("received virtio-msg get_device_info request");
                let dev_ty = DeviceType::Socket;
                let vendor_id = 0;
                resp.write_device_info(dev_ty, vendor_id);
            }
            VirtioMsgPayload::SetDeviceStatus(req) => {
                debug!("received virtio-msg set_device_status request {req:x?}");

                // virtio spec 3.1.1: Device initialization
                // 1.  Reset the device.
                // 2.  Set the ACKNOWLEDGE status bit
                // 3.  Set the DRIVER status bit
                // 4.  Read device feature bits (no status bit change)
                // 5.  Set the FEATURES_OK status bit
                // 6.  Re-read device status to ensure the FEATURES_OK bit is still set
                // 7.  Perform device-specific setup (no status bit change)
                // 8.  Set the DRIVER_OK status bit
                //
                // If any of these steps go irrecoverably wrong, the driver SHOULD set the FAILED
                // status bit to indicate that it has given up on the device (it can reset the
                // device later to restart if desired). The driver MUST NOT continue initialization in that case.

                let mut state = self.state.lock_unsaved();

                // Status can change to RESET from any state so we don't need to check the old status
                // TODO(b/433491122): This also needs to free the device's resources.
                if req.status == 0 {
                    debug!("virtio-msg driver triggered device reset");
                    state.status = 0;
                    state.vqueues = [None, None, None];
                    return Ok(());
                }

                // Status can change to FAILED from any state so we don't need to check the old status
                if req.status & VIRTIO_CONFIG_S_FAILED != 0 {
                    warn!("virtio-msg driver gave up on the device");
                    state.status = 0;
                    return Ok(());
                }

                // Check whether the status transition is valid. The ordering here is important
                // since transitioning to a new state doesn't clear the old status bits. We first
                // check the FAILED bit then check the bits in the reverse of the order we expect
                // them to be set in.
                let valid_transition: bool;
                if state.status & VIRTIO_CONFIG_S_FAILED != 0 {
                    // The only valid transition from the FAILED status is RESET which is handled above
                    error!("virtio-msg device requires reset");
                    valid_transition = false;
                } else if state.status & VIRTIO_CONFIG_S_DRIVER_OK != 0 {
                    // The only valid transitions from DRIVER_OK are FAILED or RESET which are handled above
                    valid_transition = false;
                } else if state.status & VIRTIO_CONFIG_S_FEATURES_OK != 0 {
                    // The only valid transitions from FEATURES_OK are DRIVER_OK, FAILED or RESET
                    valid_transition = req.status & VIRTIO_CONFIG_S_DRIVER_OK != 0;
                    if valid_transition {
                        TRANSPORT.device_init.signal();
                        sm::intc_raise_doorbell_irq();
                        debug!("virtio-msg driver ok");
                    }
                } else if state.status & VIRTIO_CONFIG_S_DRIVER != 0 {
                    // The only valid transitions from DRIVER are FEATURES_OK, FAILED or RESET
                    valid_transition = req.status & VIRTIO_CONFIG_S_FEATURES_OK != 0;
                    if valid_transition {
                        debug!("virtio-msg driver finished feature negotiation");
                    }
                } else if state.status & VIRTIO_CONFIG_S_ACKNOWLEDGE != 0 {
                    // The only valid transitions from ACKNOWLEDGE are DRIVER, FAILED or RESET
                    valid_transition = req.status & VIRTIO_CONFIG_S_DRIVER != 0;
                    if valid_transition {
                        debug!("virtio-msg driver knows how to drive the device");
                    }
                } else {
                    // The only valid transitions from the RESET state are ACKNOWLEDGE, FAILED or RESET
                    valid_transition = req.status & VIRTIO_CONFIG_S_ACKNOWLEDGE != 0;
                    if valid_transition {
                        debug!("virtio-msg driver recognized device as valid");
                    }
                };
                if !valid_transition {
                    // Make a copy of the new status in order to silence compiler errors
                    // about warn! taking a reference to a field in a packed structure
                    let new_status = req.status;
                    warn!(
                        "virtio-msg driver attempted invalid transition to status {new_status:x?}"
                    );
                    // virtio-msg protocol doesn't accept a response here
                    return Err(LkError::ERR_INVALID_ARGS);
                }
                // Only store the new status if the transition was valid
                state.status = req.status;
            }
            VirtioMsgPayload::GetDeviceStatus => {
                debug!("received virtio-msg get_device_status request");
                let state = self.state.lock_unsaved();
                resp.write_get_device_status(state.status);
            }
            VirtioMsgPayload::GetFeatures(req) => {
                debug!("received virtio-msg get_features request {req:x?}");
                resp.write_get_device_features(req.index, SUPPORTED_VIRTIO_FEATURES);
            }
            VirtioMsgPayload::SetFeatures((_req, requested_features)) => {
                debug!("received virtio-msg set_features request {requested_features:x?}");
                if requested_features & SUPPORTED_VIRTIO_FEATURES != SUPPORTED_VIRTIO_FEATURES {
                    warn!("driver does not support required features: {requested_features:x?}");
                }
                // TODO: don't force F_ACCESS_PLATFORM once virtio-drivers accepts it
                let _negotiated_features =
                    (requested_features & SUPPORTED_VIRTIO_FEATURES) | VIRTIO_F_ACCESS_PLATFORM;
                // TODO: forbid FEATURES_OK if features are not acceptable
            }
            VirtioMsgPayload::GetVqueue(req) => {
                debug!("received virtio-msg get_vqueue request {req:x?}");
                let state = self.state.lock_unsaved();
                let vqueue = match state.vqueues.get(req.index as usize) {
                    Some(vq) => vq.as_ref(),
                    None => {
                        return Err(LkError::ERR_INVALID_ARGS);
                    }
                };
                resp.write_get_vqueue(req.index, vqueue);
            }
            VirtioMsgPayload::AreaShare(req) => {
                debug!("received virtio-msg-ffa area_share request {req:x?}");
                let success = 'block: {
                    let idx = usize::from(req.area_id);
                    // This device implementation only supports MAX_NUM_SHM shared memory regions
                    if idx >= MAX_NUM_SHM {
                        break 'block false;
                    }
                    // If the device already received an area share request for this area ID return
                    // an error. state.share_requests has MAX_NUM_SHM elements so this indexing
                    // can't panic.
                    let mut state = self.state.lock_unsaved();
                    if state.share_requests[idx].is_some() {
                        break 'block false;
                    }
                    state.share_requests[idx] = Some(req.mem_handle);
                    true
                };
                resp.write_bus_area_share(req.area_id, success);
            }
            VirtioMsgPayload::SetVqueue(req) => {
                debug!("received virtio-msg set_vqueue request {req:x?}");
                let mut state = self.state.lock_unsaved();
                let vqueue = match state.vqueues.get_mut(req.index as usize) {
                    Some(vq) => vq,
                    None => {
                        return Err(LkError::ERR_INVALID_ARGS);
                    }
                };
                *vqueue = Some(VirtQueue {
                    size: req.size,
                    desc_table: req.descriptor_addr as BusAddress,
                    avail_ring: req.driver_addr as BusAddress,
                    used_ring: req.device_addr as BusAddress,
                });
            }
            VirtioMsgPayload::AreaUnshare(req) => {
                debug!("received virtio-msg-ffa area_unshare request {req:x?}");
                let success = 'block: {
                    let idx = usize::from(req.area_id);
                    // This device implementation only supports MAX_NUM_SHM shared memory regions
                    if idx >= MAX_NUM_SHM {
                        break 'block false;
                    }
                    // Take ownership of the ExtMemObj from memory_map in the device if it exists
                    let mapped_mem = self.state.lock_unsaved().memory_map[idx].take();

                    // If there was an ExtMemObj for the entry move ownership to
                    // unshare_requests since it cannot be dropped (i.e. unmapped
                    // from the kernel address space) in this thread.
                    if let Some(ext_mem_obj) = mapped_mem {
                        let unshare_req_entry = &mut self.unshare_requests.lock_unsaved()[idx];
                        if unshare_req_entry.is_some() {
                            break 'block false;
                        }
                        *unshare_req_entry = Some(ext_mem_obj);
                    }
                    // Notify the thread which handles the unmapping of the new request.
                    self.wake_memory_unmap.signal();
                    sm::intc_raise_doorbell_irq();
                    true
                };
                resp.write_bus_area_unshare(req.area_id, success);
            }
            VirtioMsgPayload::GetConfig(req) => {
                debug!("received virtio-msg request {req:x?}");
                // The config space for vsock devices must always be in little endian
                let mut config = (self.guest_cid as u64).to_le().unbounded_shr(req.offset);
                if req.size < 8 {
                    let mask = (1u64 << (req.size * 8)) - 1;
                    config &= mask;
                }
                resp.write_get_config(0 /* generation */, req.offset, req.size, config);
            }
            VirtioMsgPayload::EventAvailable(queue) => {
                debug!("received event avail request for queue {queue:x?}");
                // We currently use events driver tx events to notify the device rx loop
                // TODO: also make use of driver rx events. This will require non-trivial
                //       changes to the virtio-drivers/virtio-drivers-and-devices crates.
                //       See https://github.com/rcore-os/virtio-drivers/issues/208.
                if queue.index == TX_QUEUE_IDX {
                    self.rx_loop_evt
                        .lock_unsaved() // interrupts are disabled in this context
                        .as_ref()
                        .expect("rx loop event was initialized")
                        .signal(VsockRxEvent::QUEUE_EVENT);
                    sm::intc_raise_doorbell_irq(); // make sure signaled thread runs
                }
            }
            VirtioMsgPayload::EventPoll => {
                // If there is at least one queued virtio used event, write the oldest one to the
                // request/response buffer. Otherwise leave the buffer unchanged so the response
                // contains the same VIRTIO_MSG_EVENT_POLL message that was in the request.
                if let Some(virtio_used_evt) =
                    self.state.lock_unsaved().virtio_event_queue.pop_back()
                {
                    resp.write_event_used(0 /* dev_id */, virtio_used_evt.vqueue_idx);
                }
            }
            VirtioMsgPayload::UnknownBusReq(req_id) => {
                error!("ignoring virtio-msg bus request with unknown id {req_id:x?}");
            }
            VirtioMsgPayload::UnknownDeviceReq(req_id) => {
                error!("ignoring virtio-msg device request with unknown id {req_id:x?}");
            }
        }
        Ok(())
    }
}

// SAFETY: The buf argument must point to a 14-element u64 array without any aliasing references for
// the lifetime of the function.
pub unsafe extern "C" fn handle_req_callback(
    client_id: FFAClientId,
    buf_ptr: *mut u64,
) -> status_t {
    trace!("Received virtio-msg request with VM ID {client_id:?}");

    let device = TRANSPORT.get_device(client_id);

    // SAFETY: Safety requirements delegated to the callee.
    let buf_ref =
        unsafe { buf_ptr.cast::<[u64; ARM_FFA_MSG_EXTENDED_ARGS_COUNT]>().as_mut().unwrap() };
    match device.handle_req(buf_ref) {
        Ok(_) => 0,
        Err(e) => status_t::from(e),
    }
}
