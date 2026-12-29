use std::{env, thread, time::Duration};

use xhcid_interface::{
    plain, usb, ConfigureEndpointsReq, DevDesc, DeviceReqData, PortId, PortReqRecipient, PortReqTy,
    XhciClientHandle, XhciClientHandleError,
};

/// Time between polls while a port is about to change. At least the 100 ms that a new connection
/// needs to become stable.
const BUSY_INTERVAL: Duration = Duration::from_millis(100);
/// Time between polls otherwise.
const IDLE_INTERVAL: Duration = Duration::from_secs(1);
/// Number of times attaching a device is tried, until it is disconnected.
const MAX_FAILURES: u32 = 3;
/// Number of errors in a row after which the driver gives up.
const MAX_ERRORS: u32 = 32;

struct PortState {
    port: u8,
    port_sts: Option<usb::HubPortStatus>,
    handle: XhciClientHandle,
    attached: bool,
    needs_reset: bool,
    failures: u32,
}

impl PortState {
    fn status(
        &self,
        hub: &XhciClientHandle,
        usb_3: bool,
    ) -> Result<usb::HubPortStatus, XhciClientHandleError> {
        let request = |bytes: &mut [u8]| {
            hub.device_request(
                PortReqTy::Class,
                PortReqRecipient::Other,
                usb::SetupReq::GetStatus as u8,
                0,
                self.port.into(),
                DeviceReqData::In(bytes),
            )
        };
        if usb_3 {
            let mut port_sts = usb::HubPortStatusV3::default();
            request(unsafe { plain::as_mut_bytes(&mut port_sts) })?;
            Ok(usb::HubPortStatus::V3(port_sts))
        } else {
            let mut port_sts = usb::HubPortStatusV2::default();
            request(unsafe { plain::as_mut_bytes(&mut port_sts) })?;
            Ok(usb::HubPortStatus::V2(port_sts))
        }
    }

    fn feature(
        &self,
        hub: &XhciClientHandle,
        request: usb::SetupReq,
        feature: usb::HubPortFeature,
    ) -> Result<(), XhciClientHandleError> {
        hub.device_request(
            PortReqTy::Class,
            PortReqRecipient::Other,
            request as u8,
            feature as u16,
            self.port.into(),
            DeviceReqData::NoData,
        )
    }

    fn detach(&mut self) -> Result<(), XhciClientHandleError> {
        if self.attached {
            self.handle.detach()?;
            self.attached = false;
        }
        Ok(())
    }

    /// Brings the port one step closer to having its device attached. Returns whether it should be
    /// polled again soon.
    fn poll(&mut self, hub: &XhciClientHandle, usb_3: bool) -> Result<bool, XhciClientHandleError> {
        use usb::{HubPortFeature, SetupReq};

        let port_sts = self.status(hub, usb_3)?;
        if self.port_sts != Some(port_sts) {
            self.port_sts = Some(port_sts);
            log::debug!("port {} status {:X?}", self.port, port_sts);
        }

        // Ensure port is powered on
        if !port_sts.is_powered() {
            log::debug!("power on port {}", self.port);
            self.detach()?;
            self.feature(hub, SetupReq::SetFeature, HubPortFeature::PortPower)?;
            return Ok(true);
        }

        // The device was connected, disconnected, or replaced by another one since the last poll
        if port_sts.is_connection_changed() {
            self.feature(hub, SetupReq::ClearFeature, HubPortFeature::CPortConnection)?;
            self.detach()?;
            self.needs_reset = false;
            self.failures = 0;
            return Ok(true);
        }

        if port_sts.is_reset_changed() {
            self.feature(hub, SetupReq::ClearFeature, HubPortFeature::CPortReset)?;
        }

        // Ignore disconnected port
        if !port_sts.is_connected() {
            self.detach()?;
            return Ok(false);
        }

        // Wait for port in reset
        if port_sts.is_resetting() {
            self.detach()?;
            return Ok(true);
        }

        if self.failures >= MAX_FAILURES {
            return Ok(false);
        }

        // Ensure port is enabled
        if self.needs_reset || !port_sts.is_enabled() {
            log::debug!("reset port {}", self.port);
            self.detach()?;
            self.feature(hub, SetupReq::SetFeature, HubPortFeature::PortReset)?;
            self.needs_reset = false;
            return Ok(true);
        }

        if !self.attached {
            match self.handle.attach(port_sts.speed_id()) {
                Ok(()) => self.attached = true,
                Err(err) => {
                    // This is a problem of that device, the others must continue to work.
                    log::warn!("failed to attach device at port {}: {}", self.port, err);
                    self.failures += 1;
                    self.needs_reset = true;
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

fn main() {
    common::init();
    let mut args = env::args().skip(1);

    const USAGE: &'static str = "usbhubd <scheme> <port> <interface>";

    let scheme = args.next().expect(USAGE);
    let port_id = args
        .next()
        .expect(USAGE)
        .parse::<PortId>()
        .expect("Expected port ID");
    let interface_num = args
        .next()
        .expect(USAGE)
        .parse::<u8>()
        .expect("Expected integer as input of interface");

    log::info!(
        "USB HUB driver spawned with scheme `{}`, port {}, interface {}",
        scheme,
        port_id,
        interface_num
    );

    let name = format!("{}_{}_{}_hub", scheme, port_id, interface_num);
    common::setup_logging(
        "usb",
        "device",
        &name,
        common::output_level(),
        common::file_level(),
    );

    let handle =
        XhciClientHandle::new(scheme.clone(), port_id).expect("Failed to open XhciClientHandle");
    let desc: DevDesc = handle
        .get_standard_descs()
        .expect("Failed to get standard descriptors");

    let (conf_desc, if_desc) = desc
        .config_descs
        .iter()
        .find_map(|conf_desc| {
            let if_desc = conf_desc.interface_descs.iter().find_map(|if_desc| {
                if if_desc.number == interface_num {
                    Some(if_desc.clone())
                } else {
                    None
                }
            })?;
            Some((conf_desc.clone(), if_desc))
        })
        .expect("Failed to find suitable configuration");

    // Read hub descriptor
    let (ports, usb_3) = if desc.major_version() >= 3 {
        // USB 3.0 hubs
        let mut hub_desc = usb::HubDescriptorV3::default();
        handle
            .device_request(
                PortReqTy::Class,
                PortReqRecipient::Device,
                usb::SetupReq::GetDescriptor as u8,
                u16::from(usb::HubDescriptorV3::DESCRIPTOR_KIND) << 8,
                0,
                DeviceReqData::In(unsafe { plain::as_mut_bytes(&mut hub_desc) }),
            )
            .expect("Failed to read hub descriptor");
        (hub_desc.ports, true)
    } else {
        // USB 2.0 and earlier hubs
        let mut hub_desc = usb::HubDescriptorV2::default();
        handle
            .device_request(
                PortReqTy::Class,
                PortReqRecipient::Device,
                usb::SetupReq::GetDescriptor as u8,
                u16::from(usb::HubDescriptorV2::DESCRIPTOR_KIND) << 8,
                0,
                DeviceReqData::In(unsafe { plain::as_mut_bytes(&mut hub_desc) }),
            )
            .expect("Failed to read hub descriptor");
        (hub_desc.ports, false)
    };

    // Configure as hub device
    handle
        .configure_endpoints(&ConfigureEndpointsReq {
            config_desc: conf_desc.configuration_value,
            interface_desc: None, //TODO: stalls on USB 3 hub: Some(interface_num),
            alternate_setting: None, //TODO: stalls on USB 3 hub: Some(if_desc.alternate_setting),
            hub_ports: Some(ports),
        })
        .expect("Failed to configure endpoints after reading hub descriptor");

    if usb_3 {
        handle
            .device_request(
                PortReqTy::Class,
                PortReqRecipient::Device,
                0x0c, // SET_HUB_DEPTH
                port_id.hub_depth().into(),
                0,
                DeviceReqData::NoData,
            )
            .expect("Failed to set hub depth");
    }

    let mut states = Vec::new();
    for port in 1..=ports {
        let child_port_id = match port_id.child(port) {
            Ok(ok) => ok,
            Err(err) => {
                log::error!("cannot use port {port} and above: {err}");
                break;
            }
        };
        states.push(PortState {
            port,
            port_sts: None,
            handle: XhciClientHandle::new(scheme.clone(), child_port_id)
                .expect("Failed to open XhciClientHandle"),
            attached: false,
            needs_reset: false,
            failures: 0,
        });
    }

    let mut errors = 0;
    loop {
        let mut busy = false;
        for state in states.iter_mut() {
            match state.poll(&handle, usb_3) {
                Ok(port_busy) => {
                    busy |= port_busy;
                    errors = 0;
                }
                Err(err) => {
                    log::warn!("failed to handle port {}: {}", state.port, err);
                    errors += 1;
                    // The hub was most likely disconnected
                    assert!(errors < MAX_ERRORS, "too many errors");
                }
            }
        }

        //TODO: read the interrupt endpoint for changes
        thread::sleep(if busy { BUSY_INTERVAL } else { IDLE_INTERVAL });
    }
}
