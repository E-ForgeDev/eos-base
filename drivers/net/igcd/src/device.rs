use std::sync::atomic::{fence, Ordering};
use std::time::{Duration, Instant};
use std::{cmp, mem, ptr, thread};

use common::dma::Dma;
use driver_network::NetworkAdapter;
use syscall::error::{Error, Result, EIO};

const CTRL: usize = 0x0000;
const CTRL_GIO_MASTER_DISABLE: u32 = 1 << 2;
const CTRL_SLU: u32 = 1 << 6;
const CTRL_FRCSPD: u32 = 1 << 11;
const CTRL_FRCDPX: u32 = 1 << 12;
/// Resets the MAC on 82576, I210 and I350.
const CTRL_RST: u32 = 1 << 26;
/// Resets the MAC on I225/I226.
const CTRL_DEV_RST: u32 = 1 << 29;
const CTRL_PHY_RST: u32 = 1 << 31;

const STATUS: usize = 0x0008;
const STATUS_FD: u32 = 1 << 0;
const STATUS_LU: u32 = 1 << 1;
const STATUS_GIO_MASTER_ENABLE: u32 = 1 << 19;
const STATUS_SPEED_2500: u32 = 1 << 22;

const EECD: usize = 0x0010;
const EECD_AUTO_RD: u32 = 1 << 9;

const CTRL_EXT: usize = 0x0018;
const CTRL_EXT_DRV_LOAD: u32 = 1 << 28;

const MDIC: usize = 0x0020;
const MDIC_OP_WRITE: u32 = 1 << 26;
const MDIC_OP_READ: u32 = 1 << 27;
const MDIC_READY: u32 = 1 << 28;
const MDIC_ERROR: u32 = 1 << 30;

const PHY_CONTROL: u32 = 0;
const PHY_RESTART_AUTONEG: u16 = 1 << 9;
const PHY_POWER_DOWN: u16 = 1 << 11;
const PHY_AUTONEG: u16 = 1 << 12;

const RCTL: usize = 0x0100;
const RCTL_EN: u32 = 1 << 1;
const RCTL_BAM: u32 = 1 << 15;
const RCTL_SECRC: u32 = 1 << 26;

const TCTL: usize = 0x0400;
const TCTL_EN: u32 = 1 << 1;
const TCTL_PSP: u32 = 1 << 3;
const TCTL_CT: u32 = 0xFF << 4;
const TCTL_CT_15: u32 = 15 << 4;
const TCTL_RTLC: u32 = 1 << 24;

/// PHY power management, I225/I226 only.
const PHPM: usize = 0x0E14;
const PHPM_GO_LINKD: u32 = 1 << 5;
const PHPM_RST_COMPL: u32 = 1 << 8;

/// Interrupt cause, mask set, mask clear and auto mask. The two families keep them at different
/// addresses.
struct Causes {
    icr: usize,
    ims: usize,
    imc: usize,
    iam: usize,
}
const IGC_CAUSES: Causes = Causes {
    icr: 0x1500,
    ims: 0x1508,
    imc: 0x150C,
    iam: 0x1510,
};
const IGB_CAUSES: Causes = Causes {
    icr: 0x00C0,
    ims: 0x00D0,
    imc: 0x00D8,
    iam: 0x00E0,
};
const INT_LSC: u32 = 1 << 2;
const INT_RXDMT0: u32 = 1 << 4;
const INT_RXO: u32 = 1 << 6;
const INT_RXT0: u32 = 1 << 7;

const GPIE: usize = 0x1514;
const GPIE_NSICR: u32 = 1 << 0;
const GPIE_MSIX_MODE: u32 = 1 << 4;
const GPIE_EIAME: u32 = 1 << 30;
const GPIE_PBA: u32 = 1 << 31;

const EIMS: usize = 0x1524;
const EIMC: usize = 0x1528;
const EIAC: usize = 0x152C;
const EIAM: usize = 0x1530;
const IVAR0: usize = 0x1700;
const IVAR_MISC: usize = 0x1740;
const IVAR_VALID: u32 = 1 << 7;

const RDBAL: usize = 0x2800;
const RDBAH: usize = 0x2804;
const RDLEN: usize = 0x2808;
const SRRCTL: usize = 0x280C;
const SRRCTL_ADV_ONEBUF: u32 = 1 << 25;
const RDH: usize = 0x2810;
const RDT: usize = 0x2818;
const RXDCTL: usize = 0x2828;

const TDBAL: usize = 0x3800;
const TDBAH: usize = 0x3804;
const TDLEN: usize = 0x3808;
const TDH: usize = 0x3810;
const TDT: usize = 0x3818;
const TXDCTL: usize = 0x3828;

/// Prefetch and host thresholds of 8 descriptors, write-back at once, queue enabled.
const DCTL: u32 = 8 | 8 << 8 | DCTL_ENABLE;
const DCTL_ENABLE: u32 = 1 << 25;

const MTA: usize = 0x5200;
const RAL0: usize = 0x5400;
const RAH0: usize = 0x5404;

const MANC: usize = 0x5820;
const MANC_BLK_PHY_RST: u32 = 1 << 18;

const SWSM: usize = 0x5B50;
const SWSM_SMBI: u32 = 1 << 0;
const SWSM_SWESMBI: u32 = 1 << 1;
const SW_FW_SYNC: usize = 0x5B5C;
const SYNC_PHY0: u32 = 1 << 1;

const RX_DD: u64 = 1 << 0;
const RX_EOP: u64 = 1 << 1;
const RX_RXE: u64 = 1 << 31;

const TX_DATA: u64 = 0x3 << 20;
const TX_EOP: u64 = 1 << 24;
const TX_IFCS: u64 = 1 << 25;
const TX_RS: u64 = 1 << 27;
const TX_DEXT: u64 = 1 << 29;
const TX_PAYLEN_SHIFT: u32 = 32 + 14;
const TX_DD: u64 = 1 << 32;

const BUFFER: usize = 2048;
const RX_RING: usize = 128;
const TX_RING: usize = 64;
/// Largest frame without its checksum: 1500 bytes, the header and one VLAN tag.
const MAX_FRAME: usize = 1518;

/// Advanced descriptor. Software writes the buffer address and, for transmit, the command; the
/// device writes the result over it.
#[derive(Clone, Copy)]
#[repr(C, align(16))]
struct Desc([u64; 2]);

type Ring<const N: usize> = Dma<[Desc; N]>;
type Buffers<const N: usize> = Dma<[[u8; BUFFER]; N]>;

unsafe fn desc_status<const N: usize>(ring: &Ring<N>, index: usize) -> u64 {
    let desc = ring.as_ptr().add(index);
    ptr::read_volatile(ptr::addr_of!((*desc).0[1]))
}

unsafe fn desc_write<const N: usize>(ring: &mut Ring<N>, index: usize, value: [u64; 2]) {
    ptr::write_volatile(ring.as_mut_ptr().add(index), Desc(value));
}

pub struct Igc {
    base: *mut u8,
    /// I225/I226, as opposed to the gigabit parts.
    is_igc: bool,
    causes: &'static Causes,
    msix: bool,
    mac_address: [u8; 6],
    rx_ring: Ring<RX_RING>,
    rx_buffers: Buffers<RX_RING>,
    rx_index: usize,
    tx_ring: Ring<TX_RING>,
    tx_buffers: Buffers<TX_RING>,
    /// Next descriptor to fill.
    tx_index: usize,
    /// Oldest descriptor the device may still be using.
    tx_clean: usize,
}

impl NetworkAdapter for Igc {
    fn mac_address(&mut self) -> [u8; 6] {
        self.mac_address
    }

    fn available_for_read(&mut self) -> usize {
        self.skip_bad_frames();
        let status = unsafe { desc_status(&self.rx_ring, self.rx_index) };
        if status & RX_DD != 0 {
            Self::rx_length(status)
        } else {
            0
        }
    }

    fn read_packet(&mut self, buf: &mut [u8]) -> Result<Option<usize>> {
        self.skip_bad_frames();
        let status = unsafe { desc_status(&self.rx_ring, self.rx_index) };
        if status & RX_DD == 0 {
            return Ok(None);
        }
        // The frame must not be read before the status that says it is there.
        fence(Ordering::Acquire);

        let count = cmp::min(buf.len(), Self::rx_length(status));
        buf[..count].copy_from_slice(&self.rx_buffers[self.rx_index][..count]);
        self.rx_release();
        Ok(Some(count))
    }

    fn write_packet(&mut self, buf: &[u8]) -> Result<usize> {
        if buf.len() > MAX_FRAME {
            return Err(Error::new(syscall::error::EMSGSIZE));
        }

        // One slot stays empty, because head == tail means an empty ring to the device.
        let next = (self.tx_index + 1) % TX_RING;
        let deadline = Instant::now() + Duration::from_millis(2);
        loop {
            self.tx_reclaim();
            if next != self.tx_clean {
                break;
            }
            if !self.link_up() || Instant::now() > deadline {
                // Nothing drains the ring without a link. Losing a frame is normal on ethernet;
                // stopping the network stack is not.
                log::trace!("igcd: transmit ring full, frame dropped");
                return Ok(buf.len());
            }
            thread::yield_now();
        }

        let index = self.tx_index;
        self.tx_buffers[index][..buf.len()].copy_from_slice(buf);
        let length = buf.len() as u64;
        let command = TX_DATA | TX_EOP | TX_IFCS | TX_RS | TX_DEXT | length;
        let address = self.tx_buffers.physical() as u64 + (index * BUFFER) as u64;
        unsafe {
            desc_write(
                &mut self.tx_ring,
                index,
                [address, command | length << TX_PAYLEN_SHIFT],
            );
        }
        self.tx_index = next;
        fence(Ordering::SeqCst);
        self.write(TDT, next as u32);
        Ok(buf.len())
    }
}

impl Igc {
    /// # Safety
    ///
    /// `base` must be the mapped register BAR of a supported device that nothing else drives.
    pub unsafe fn new(base: *mut u8, device_id: u16, msix: bool) -> Result<Self> {
        let is_igc = !matches!(device_id, 0x10C9 | 0x1521 | 0x1533 | 0x1539 | 0x157B);
        let mut device = Igc {
            base,
            is_igc,
            causes: if is_igc { &IGC_CAUSES } else { &IGB_CAUSES },
            msix,
            mac_address: [0; 6],
            rx_ring: Dma::zeroed()?.assume_init(),
            rx_buffers: Dma::zeroed()?.assume_init(),
            rx_index: 0,
            tx_ring: Dma::zeroed()?.assume_init(),
            tx_buffers: Dma::zeroed()?.assume_init(),
            tx_index: 0,
            tx_clean: 0,
        };
        device.reset()?;
        device.read_mac_address()?;
        device.start_link();
        device.init_receive()?;
        device.init_transmit()?;
        device.enable_interrupts();
        device.wait_for_link();
        Ok(device)
    }

    fn read(&self, register: usize) -> u32 {
        // SAFETY: every register constant lies inside the BAR that `new` was given.
        unsafe { ptr::read_volatile(self.base.add(register) as *const u32) }
    }

    fn write(&self, register: usize, value: u32) {
        // SAFETY: as in `read`.
        unsafe { ptr::write_volatile(self.base.add(register) as *mut u32, value) }
    }

    /// Wait until `done`, polling every 100 us. False = it did not happen in time.
    fn wait(&self, limit: Duration, done: impl Fn(&Self) -> bool) -> bool {
        let deadline = Instant::now() + limit;
        while !done(self) {
            if Instant::now() > deadline {
                return false;
            }
            thread::sleep(Duration::from_micros(100));
        }
        true
    }

    fn mask_interrupts(&self) {
        self.write(self.causes.imc, !0);
        self.write(EIMC, !0);
        self.read(self.causes.icr);
    }

    fn reset(&mut self) -> Result<()> {
        if self.read(STATUS) == !0 {
            log::error!("igcd: the device does not answer");
            return Err(Error::new(EIO));
        }

        // Let transfers in flight finish: a reset in the middle of one can hang the bus.
        self.write(CTRL, self.read(CTRL) | CTRL_GIO_MASTER_DISABLE);
        if !self.wait(Duration::from_millis(100), |d| {
            d.read(STATUS) & STATUS_GIO_MASTER_ENABLE == 0
        }) {
            log::warn!("igcd: bus transfers did not stop before the reset");
        }

        self.mask_interrupts();
        self.write(RCTL, 0);
        self.write(TCTL, TCTL_PSP);
        self.read(STATUS);
        thread::sleep(Duration::from_millis(10));

        let reset = if self.is_igc { CTRL_DEV_RST } else { CTRL_RST };
        self.write(CTRL, self.read(CTRL) | reset);
        // The registers must not be touched right after the reset starts.
        thread::sleep(Duration::from_millis(5));
        if !self.wait(Duration::from_millis(100), |d| d.read(CTRL) & reset == 0) {
            log::error!("igcd: the reset did not finish");
            return Err(Error::new(EIO));
        }
        // Not fatal: a card without an EEPROM never reports this.
        if !self.wait(Duration::from_millis(100), |d| {
            d.read(EECD) & EECD_AUTO_RD != 0
        }) {
            log::warn!("igcd: the EEPROM was not read after the reset");
        }

        self.mask_interrupts();
        self.write(CTRL, self.read(CTRL) & !CTRL_GIO_MASTER_DISABLE);
        self.write(CTRL_EXT, self.read(CTRL_EXT) | CTRL_EXT_DRV_LOAD);
        for i in 0..128 {
            self.write(MTA + i * 4, 0);
        }
        Ok(())
    }

    fn read_mac_address(&mut self) -> Result<()> {
        let low = self.read(RAL0).to_le_bytes();
        let high = self.read(RAH0).to_le_bytes();
        let mac = [low[0], low[1], low[2], low[3], high[0], high[1]];
        if mac == [0; 6] || mac[0] & 1 != 0 {
            log::error!("igcd: no valid MAC address: {mac:02X?}");
            return Err(Error::new(EIO));
        }
        log::debug!("igcd: MAC {mac:02X?}");
        self.mac_address = mac;
        Ok(())
    }

    /// Take the PHY from the management firmware, which shares it with us.
    fn lock_phy(&self) -> bool {
        self.wait(Duration::from_secs(1), |d| {
            if d.read(SWSM) & SWSM_SMBI != 0 {
                return false;
            }
            d.write(SWSM, d.read(SWSM) | SWSM_SWESMBI);
            let mut locked = false;
            if d.read(SWSM) & SWSM_SWESMBI != 0 {
                let sync = d.read(SW_FW_SYNC);
                if sync & (SYNC_PHY0 | SYNC_PHY0 << 16) == 0 {
                    d.write(SW_FW_SYNC, sync | SYNC_PHY0);
                    locked = true;
                }
            }
            d.write(SWSM, d.read(SWSM) & !(SWSM_SMBI | SWSM_SWESMBI));
            locked
        })
    }

    fn unlock_phy(&self) {
        self.wait(Duration::from_millis(100), |d| {
            d.read(SWSM) & SWSM_SMBI == 0
        });
        self.write(SW_FW_SYNC, self.read(SW_FW_SYNC) & !SYNC_PHY0);
        self.write(SWSM, self.read(SWSM) & !(SWSM_SMBI | SWSM_SWESMBI));
    }

    fn mdic(&self, operation: u32, register: u32, value: u16) -> Option<u16> {
        // I225/I226 answer on PHY address 0, the older parts on 1.
        let phy = if self.is_igc { 0 } else { 1 };
        self.write(
            MDIC,
            operation | phy << 21 | register << 16 | u32::from(value),
        );
        let ready = self.wait(Duration::from_millis(100), |d| {
            d.read(MDIC) & MDIC_READY != 0
        });
        let mdic = self.read(MDIC);
        (ready && mdic & MDIC_ERROR == 0).then_some(mdic as u16)
    }

    /// Start negotiating a link. A failure here is only logged: firmware usually leaves the PHY
    /// negotiating already.
    fn start_link(&self) {
        let ctrl = self.read(CTRL) & !(CTRL_FRCSPD | CTRL_FRCDPX) | CTRL_SLU;
        self.write(CTRL, ctrl);

        if !self.lock_phy() {
            log::warn!("igcd: the PHY is in use by firmware, leaving it as it is");
            return;
        }

        if self.is_igc {
            if self.read(MANC) & MANC_BLK_PHY_RST == 0 {
                self.write(CTRL, ctrl | CTRL_PHY_RST);
                self.read(STATUS);
                thread::sleep(Duration::from_micros(100));
                self.write(CTRL, ctrl);
                self.read(STATUS);
                thread::sleep(Duration::from_micros(150));
                if !self.wait(Duration::from_millis(100), |d| {
                    d.read(PHPM) & PHPM_RST_COMPL != 0
                }) {
                    log::warn!("igcd: the PHY reset did not finish");
                }
            }
            self.write(PHPM, self.read(PHPM) & !PHPM_GO_LINKD);
        }

        // Another system may have left the PHY powered down.
        let control = self.mdic(MDIC_OP_READ, PHY_CONTROL, 0).and_then(|control| {
            self.mdic(
                MDIC_OP_WRITE,
                PHY_CONTROL,
                control & !PHY_POWER_DOWN | PHY_AUTONEG | PHY_RESTART_AUTONEG,
            )
        });
        if control.is_none() {
            log::warn!("igcd: the PHY does not answer");
        }
        self.unlock_phy();
    }

    fn enable_queue(&self, register: usize) -> Result<()> {
        self.write(register, DCTL);
        if self.wait(Duration::from_millis(100), |d| {
            d.read(register) & DCTL_ENABLE != 0
        }) {
            Ok(())
        } else {
            log::error!("igcd: queue {register:#X} did not start");
            Err(Error::new(EIO))
        }
    }

    fn init_receive(&mut self) -> Result<()> {
        for i in 0..RX_RING {
            self.rx_arm(i);
        }
        let ring = self.rx_ring.physical() as u64;
        self.write(RDBAL, ring as u32);
        self.write(RDBAH, (ring >> 32) as u32);
        self.write(RDLEN, (RX_RING * mem::size_of::<Desc>()) as u32);
        self.write(SRRCTL, SRRCTL_ADV_ONEBUF | (BUFFER / 1024) as u32);
        self.write(RDH, 0);
        self.write(RDT, 0);
        self.enable_queue(RXDCTL)?;
        self.write(RCTL, RCTL_EN | RCTL_BAM | RCTL_SECRC);
        fence(Ordering::SeqCst);
        self.write(RDT, RX_RING as u32 - 1);
        Ok(())
    }

    fn init_transmit(&mut self) -> Result<()> {
        let ring = self.tx_ring.physical() as u64;
        self.write(TDBAL, ring as u32);
        self.write(TDBAH, (ring >> 32) as u32);
        self.write(TDLEN, (TX_RING * mem::size_of::<Desc>()) as u32);
        self.write(TDH, 0);
        self.write(TDT, 0);
        self.enable_queue(TXDCTL)?;
        let tctl = self.read(TCTL) & !TCTL_CT;
        self.write(TCTL, tctl | TCTL_CT_15 | TCTL_PSP | TCTL_RTLC | TCTL_EN);
        Ok(())
    }

    fn enable_interrupts(&self) {
        self.write(self.causes.iam, 0);
        self.write(EIAM, 0);
        if self.msix {
            // Everything goes to vector 0: receive in the low byte of IVAR0, link changes in the
            // second byte of IVAR_MISC. The device clears and re-arms the cause by itself.
            self.write(GPIE, GPIE_MSIX_MODE | GPIE_EIAME | GPIE_PBA | GPIE_NSICR);
            self.write(IVAR0, IVAR_VALID);
            self.write(IVAR_MISC, IVAR_VALID << 8);
            self.write(EIAC, 1);
            self.write(EIMS, 1);
        } else {
            self.write(GPIE, GPIE_NSICR);
        }
        self.unmask_causes();
    }

    /// Called again after every read of the causes, as Intel's driver does: the read may mask them.
    fn unmask_causes(&self) {
        // With MSI-X, receive is signalled through EIMS instead.
        let receive = INT_RXDMT0 | INT_RXO | INT_RXT0;
        self.write(
            self.causes.ims,
            if self.msix {
                INT_LSC
            } else {
                INT_LSC | receive
            },
        );
    }

    /// True when the interrupt was ours.
    pub fn irq(&mut self) -> bool {
        // Reading clears it.
        let cause = self.read(self.causes.icr);
        self.unmask_causes();
        if cause & INT_LSC != 0 {
            self.log_link();
        }
        self.msix || cause != 0
    }

    fn link_up(&self) -> bool {
        self.read(STATUS) & STATUS_LU != 0
    }

    /// Give the link a few seconds, so that DHCP does not run before there is one. Without a
    /// cable the driver carries on and picks the link up later.
    fn wait_for_link(&self) {
        self.wait(Duration::from_secs(5), Self::link_up);
        self.log_link();
    }

    fn log_link(&self) {
        let status = self.read(STATUS);
        if status & STATUS_LU == 0 {
            log::info!("igcd: link down");
            return;
        }
        let speed = match (status >> 6) & 0b11 {
            0b00 => 10,
            0b01 => 100,
            _ if self.is_igc && status & STATUS_SPEED_2500 != 0 => 2500,
            _ => 1000,
        };
        let duplex = if status & STATUS_FD != 0 {
            "full"
        } else {
            "half"
        };
        log::info!("igcd: link up, {speed} Mb/s, {duplex} duplex");
    }

    fn rx_length(status: u64) -> usize {
        cmp::min((status >> 32) as u16 as usize, BUFFER)
    }

    fn rx_arm(&mut self, index: usize) {
        let address = self.rx_buffers.physical() as u64 + (index * BUFFER) as u64;
        // SAFETY: `index` is below RX_RING at both call sites.
        unsafe { desc_write(&mut self.rx_ring, index, [address, 0]) };
    }

    /// Give the current buffer back to the device and move on to the next one.
    fn rx_release(&mut self) {
        let index = self.rx_index;
        self.rx_arm(index);
        self.rx_index = (index + 1) % RX_RING;
        fence(Ordering::SeqCst);
        self.write(RDT, index as u32);
    }

    /// Drop frames with a receive error and frames that did not fit one buffer.
    fn skip_bad_frames(&mut self) {
        for _ in 0..RX_RING {
            let status = unsafe { desc_status(&self.rx_ring, self.rx_index) };
            if status & RX_DD == 0 || status & (RX_EOP | RX_RXE) == RX_EOP {
                return;
            }
            log::debug!("igcd: bad frame dropped, status {status:#X}");
            self.rx_release();
        }
    }

    fn tx_reclaim(&mut self) {
        while self.tx_clean != self.tx_index
            && unsafe { desc_status(&self.tx_ring, self.tx_clean) } & TX_DD != 0
        {
            self.tx_clean = (self.tx_clean + 1) % TX_RING;
        }
    }
}
