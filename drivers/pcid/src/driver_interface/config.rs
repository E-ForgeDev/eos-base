use std::collections::BTreeMap;
use std::ops::Range;

use serde::Deserialize;

use crate::driver_interface::FullDeviceId;

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Config {
    pub drivers: Vec<DriverConfig>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct DriverConfig {
    pub name: Option<String>,
    pub class: Option<u8>,
    pub subclass: Option<u8>,
    pub interface: Option<u8>,
    pub ids: Option<BTreeMap<String, Vec<u16>>>,
    pub vendor: Option<u16>,
    pub device: Option<u16>,
    pub device_id_range: Option<Range<u16>>,
    pub command: Vec<String>,
}

impl DriverConfig {
    pub fn match_function(&self, id: &FullDeviceId) -> bool {
        if let Some(class) = self.class {
            if class != id.class {
                return false;
            }
        }

        if let Some(subclass) = self.subclass {
            if subclass != id.subclass {
                return false;
            }
        }

        if let Some(interface) = self.interface {
            if interface != id.interface {
                return false;
            }
        }

        if let Some(ref ids) = self.ids {
            let mut device_found = false;
            for (vendor, devices) in ids {
                let vendor_without_prefix = vendor.trim_start_matches("0x");
                // Two distinct bugs used to share this line, and both matter more once
                // R-802 makes the driver catalog a downloaded file:
                //   * `.unwrap()` — one malformed vendor key panicked pcid mid-scan, and
                //     because match_function runs for every driver against every device,
                //     a single hostile entry took out ALL driver binding at boot.
                //   * `i64::from_str_radix(..) as u16` — a silently truncating cast, so
                //     "0x11111000" parsed happily and then matched vendor 0x1000: an
                //     entry could claim a device it does not name.
                // Parsing straight into u16 rejects out-of-range, and a bad key now skips
                // its own entry (loudly) instead of killing the process. Failing closed on
                // the entry keeps every well-formed driver in the same file working.
                let vendor = match u16::from_str_radix(vendor_without_prefix, 16) {
                    Ok(vendor) => vendor,
                    Err(_) => {
                        log::warn!(
                            "pcid: driver {:?}: ignoring vendor key {:?} — not a 16-bit hex id",
                            self.name,
                            vendor,
                        );
                        continue;
                    }
                };

                if vendor != id.vendor_id {
                    continue;
                }

                for device in devices {
                    if *device == id.device_id {
                        device_found = true;
                        break;
                    }
                }
            }
            if !device_found {
                return false;
            }
        } else {
            if let Some(vendor) = self.vendor {
                if vendor != id.vendor_id {
                    return false;
                }
            }

            if let Some(device) = self.device {
                if device != id.device_id {
                    return false;
                }
            }
        }

        if let Some(ref device_id_range) = self.device_id_range {
            if id.device_id < device_id_range.start || device_id_range.end <= id.device_id {
                return false;
            }
        }

        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver_interface::FullDeviceId;

    fn dev(vendor_id: u16, device_id: u16) -> FullDeviceId {
        FullDeviceId {
            vendor_id,
            device_id,
            class: 0,
            subclass: 0,
            interface: 0,
            revision: 0,
        }
    }

    fn with_ids(pairs: &[(&str, &[u16])]) -> DriverConfig {
        DriverConfig {
            name: Some("test".into()),
            ids: Some(
                pairs
                    .iter()
                    .map(|(k, v)| ((*k).to_string(), v.to_vec()))
                    .collect(),
            ),
            ..Default::default()
        }
    }

    #[test]
    fn well_formed_vendor_key_still_matches() {
        assert!(with_ids(&[("0x1af4", &[0x1001])]).match_function(&dev(0x1af4, 0x1001)));
    }

    /// R-803: the whole point — a malformed key must not panic. This used to abort
    /// pcid mid-scan and take every other driver's binding down with it.
    #[test]
    fn malformed_vendor_key_does_not_panic() {
        assert!(!with_ids(&[("nonsense", &[0x1001])]).match_function(&dev(0x1af4, 0x1001)));
        assert!(!with_ids(&[("", &[0x1001])]).match_function(&dev(0x1af4, 0x1001)));
        assert!(!with_ids(&[("0x", &[0x1001])]).match_function(&dev(0x1af4, 0x1001)));
    }

    /// The truncation half: `i64::from_str_radix("11111000", 16) as u16` == 0x1000,
    /// so an oversized key silently matched a vendor it never named.
    #[test]
    fn oversized_vendor_key_does_not_match_truncated_vendor() {
        assert!(!with_ids(&[("0x11111000", &[0x1001])]).match_function(&dev(0x1000, 0x1001)));
    }

    /// A hostile entry must cost only itself: the good key in the same config still binds.
    #[test]
    fn one_bad_key_does_not_disable_the_others() {
        let cfg = with_ids(&[("zzzz", &[0x1001]), ("0x1af4", &[0x1001])]);
        assert!(cfg.match_function(&dev(0x1af4, 0x1001)));
    }
}
