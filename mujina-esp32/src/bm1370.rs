//! BM1370 4-chip ASIC chain UART1 driver for NerdQX Rev 1.0 (ESP32-S3R8).
//!
//! Protocol helpers (CRC5, CRC16, packet builders, nonce parsing) are pure
//! `no_std` functions for host unit testing. The hardware `Bm1370Chain` driver
//! is gated behind `#[cfg(feature = "esp32s3")]`.

/// Number of BM1370 ASICs in the NerdQX Rev 1.0 chain.
pub const NUM_CHIPS: u8 = 4;

/// Initial UART baud rate after ASIC hardware reset.
pub const BAUD_INIT: u32 = 115_200;

/// Operational UART baud rate after chain initialization.
pub const BAUD_OPERATIONAL: u32 = 1_000_000;

/// Address spacing between chips in a 4-chip BM1370 chain (`256 / 4 = 0x40`).
pub const CHIP_ADDR_INTERVAL: u8 = 0x40;

/// BM1370 command/work frame preamble.
pub const PREAMBLE: [u8; 2] = [0x55, 0xAA];

/// BM1370 response frame preamble.
pub const RESP_PREAMBLE: [u8; 2] = [0xAA, 0x55];

// Packet type/command bits.
const TYPE_JOB: u8 = 0x21;
const TYPE_CMD: u8 = 0x40;
const CMD_ALL: u8 = 0x10;
const CMD_SET_ADDR: u8 = 0x00;
const CMD_WRITE_REG: u8 = 0x01;
const CMD_READ_REG: u8 = 0x02;
const CMD_CHAIN_INACTIVE: u8 = 0x03;

// Key BM1370 registers.
pub const REG_PLL0_PARAM: u8 = 0x08;
pub const REG_TICKET_MASK: u8 = 0x14;
pub const REG_MISC_CONTROL: u8 = 0x18;
pub const REG_FAST_UART_CFG: u8 = 0x28;
pub const REG_CORE_REG_CTRL: u8 = 0x3C;
pub const REG_IO_DRIVER_STRENGTH: u8 = 0x58;
pub const REG_VERSION_ROLLING: u8 = 0xA4;
pub const REG_INIT_CONTROL: u8 = 0xA8;

/// Decoded nonce hit returned by a BM1370 chip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NonceHit {
    pub nonce: u32,
    pub job_id: u8,
    pub version_bits: u16,
    pub chip_index: u8,
}

/// Map a 32-bit nonce to its owning chip index (`0..4`) in a 4-chip chain.
#[inline]
pub const fn chip_index_for_nonce(nonce: u32) -> u8 {
    ((nonce as u64 * 4) >> 32) as u8
}

/// Bitmain CRC-5 (polynomial `x^5 + x^2 + 1`, init `0x1F`) over `bit_len` MSB-first bits.
pub fn crc5_bits(data: &[u8], bit_len: usize) -> u8 {
    let mut crc = 0x1Fu8;
    for bit_idx in 0..bit_len {
        let byte = data.get(bit_idx / 8).copied().unwrap_or(0);
        let din = (byte >> (7 - (bit_idx % 8))) & 1;
        let msb = (crc >> 4) & 1;
        let fb = din ^ msb;
        crc = ((crc << 1) & 0x1F) ^ if fb != 0 { 0x05 } else { 0x00 };
    }
    crc & 0x1F
}

/// Convenience CRC-5 over all bytes of `data`.
pub fn crc5(data: &[u8]) -> u8 {
    crc5_bits(data, data.len() * 8)
}

/// CRC-16/CCITT-FALSE (polynomial `0x1021`, init `0xFFFF`) used for BM1370 work packets.
pub fn crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &b in data {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            if (crc & 0x8000) != 0 {
                crc = (crc << 1) ^ 0x1021;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

/// Build an 11-byte BM1370 register write command (`0x55 0xAA ...`).
pub fn build_write_reg(all: bool, chip_addr: u8, reg: u8, val: u32) -> [u8; 11] {
    let mut pkt = [0u8; 11];
    pkt[0] = PREAMBLE[0];
    pkt[1] = PREAMBLE[1];
    pkt[2] = TYPE_CMD | CMD_WRITE_REG | if all { CMD_ALL } else { 0 };
    pkt[3] = 9;
    pkt[4] = if all { 0 } else { chip_addr };
    pkt[5] = reg;
    pkt[6..10].copy_from_slice(&val.to_be_bytes());
    pkt[10] = crc5_bits(&pkt[2..10], 8 * 8 + 3);
    pkt
}

/// Build a 7-byte BM1370 register read command (`0x55 0xAA ...`).
pub fn build_read_reg(all: bool, chip_addr: u8, reg: u8) -> [u8; 7] {
    let mut pkt = [0u8; 7];
    pkt[0] = PREAMBLE[0];
    pkt[1] = PREAMBLE[1];
    pkt[2] = TYPE_CMD | CMD_READ_REG | if all { CMD_ALL } else { 0 };
    pkt[3] = 5;
    pkt[4] = if all { 0 } else { chip_addr };
    pkt[5] = reg;
    pkt[6] = crc5_bits(&pkt[2..6], 4 * 8 + 3);
    pkt
}

/// Build a 7-byte BM1370 set-chip-address command.
pub fn build_set_addr(chip_addr: u8) -> [u8; 7] {
    let mut pkt = [0u8; 7];
    pkt[0] = PREAMBLE[0];
    pkt[1] = PREAMBLE[1];
    pkt[2] = TYPE_CMD | CMD_SET_ADDR;
    pkt[3] = 5;
    pkt[4] = chip_addr;
    pkt[5] = 0;
    pkt[6] = crc5_bits(&pkt[2..6], 4 * 8 + 3);
    pkt
}

/// Build a 7-byte BM1370 chain-inactive broadcast command.
pub fn build_chain_inactive() -> [u8; 7] {
    let mut pkt = [0u8; 7];
    pkt[0] = PREAMBLE[0];
    pkt[1] = PREAMBLE[1];
    pkt[2] = TYPE_CMD | CMD_ALL | CMD_CHAIN_INACTIVE;
    pkt[3] = 5;
    pkt[4] = 0;
    pkt[5] = 0;
    pkt[6] = crc5_bits(&pkt[2..6], 4 * 8 + 3);
    pkt
}

/// Build an 88-byte BM1370 work packet (`0x55 0xAA 0x21 ... CRC16`).
pub fn build_work_packet(
    job_id: u8,
    version: u32,
    prev_hash: &[u8; 32],
    merkle_root: &[u8; 32],
    ntime: u32,
    nbits: u32,
) -> [u8; 88] {
    let mut pkt = [0u8; 88];
    pkt[0] = PREAMBLE[0];
    pkt[1] = PREAMBLE[1];
    pkt[2] = TYPE_JOB;
    pkt[3] = 86; // payload length excluding 2-byte preamble
    pkt[4] = job_id;
    pkt[5] = 1; // num_midstates = 1 (version rolling enabled)
    pkt[6..10].copy_from_slice(&0u32.to_le_bytes()); // starting nonce
    pkt[10..14].copy_from_slice(&nbits.to_le_bytes());
    pkt[14..18].copy_from_slice(&ntime.to_le_bytes());
    pkt[18..50].copy_from_slice(merkle_root);
    pkt[50..82].copy_from_slice(prev_hash);
    pkt[82..86].copy_from_slice(&version.to_le_bytes());
    let crc = crc16(&pkt[2..86]);
    pkt[86..88].copy_from_slice(&crc.to_be_bytes());
    pkt
}

/// Parse an 11-byte BM1370 nonce response frame (`0xAA 0x55 ...`).
pub fn parse_nonce_frame(frame: &[u8; 11]) -> Option<NonceHit> {
    if frame[0] != RESP_PREAMBLE[0] || frame[1] != RESP_PREAMBLE[1] {
        return None;
    }
    if (frame[10] & 0x80) == 0 {
        return None;
    }
    let nonce = u32::from_le_bytes([frame[2], frame[3], frame[4], frame[5]]);
    let job_id = frame[7];
    let version_bits = u16::from_be_bytes([frame[8], frame[9]]);
    Some(NonceHit {
        nonce,
        job_id,
        version_bits,
        chip_index: chip_index_for_nonce(nonce),
    })
}

/// Compute a BM1370 PLL0 register word for `freq_mhz` (25 MHz reference crystal).
pub fn pll_reg_for_freq(freq_mhz: u16) -> u32 {
    let target = freq_mhz.clamp(50, 1200) as u32;
    let ref_div: u32 = 2;
    let post_div1: u32 = 1;
    let post_div2: u32 = 1;
    // f_out = 25 * fb_div / (ref_div * post_div1 * post_div2)
    let fb_div = ((target * ref_div * post_div1 * post_div2) / 25).clamp(16, 255);
    0x4000_0000 | (fb_div << 16) | (ref_div << 8) | ((post_div1 - 1) << 4) | (post_div2 - 1)
}

#[cfg(feature = "esp32s3")]
mod esp32s3_driver {
    use super::*;
    use crate::hw_pins::{ASIC_RST, UART1_RX, UART1_TX};
    use esp_idf_svc::hal::delay::FreeRtos;
    use esp_idf_svc::hal::gpio::{AnyIOPin, AnyOutputPin, Output, PinDriver};
    use esp_idf_svc::hal::uart::{config::Config, UartDriver, UART1};
    use esp_idf_svc::hal::units::Hertz;
    use esp_idf_svc::sys::EspError;

    /// ESP-IDF UART1 driver for the 4-chip BM1370 chain on NerdQX Rev 1.0.
    ///
    /// Expected NerdQX Rev 1.0 pins from `crate::hw_pins`:
    /// - `UART1_TX` = GPIO17
    /// - `UART1_RX` = GPIO18
    /// - `ASIC_RST` = GPIO1
    pub struct Bm1370Chain<'d> {
        uart: UartDriver<'d>,
        asic_rst: PinDriver<'d, AnyOutputPin, Output>,
        rx_buf: [u8; 11],
        rx_len: usize,
    }

    impl<'d> Bm1370Chain<'d> {
        /// Create a new BM1370 chain driver on UART1 at `BAUD_INIT` (115200 baud).
        pub fn new(
            uart1: UART1,
            tx: AnyIOPin,
            rx: AnyIOPin,
            rst: AnyOutputPin,
        ) -> Result<Self, EspError> {
            debug_assert_eq!(UART1_TX, 17);
            debug_assert_eq!(UART1_RX, 18);
            debug_assert_eq!(ASIC_RST, 1);

            let cfg = Config::new().baudrate(Hertz(BAUD_INIT));
            let uart = UartDriver::new(
                uart1,
                tx,
                rx,
                Option::<AnyIOPin>::None,
                Option::<AnyIOPin>::None,
                &cfg,
            )?;
            let asic_rst = PinDriver::output(rst)?;
            Ok(Self {
                uart,
                asic_rst,
                rx_buf: [0u8; 11],
                rx_len: 0,
            })
        }

        /// Hardware-reset the 4-chip BM1370 chain, enumerate addresses, switch to
        /// 1_000_000 baud, and program the target PLL frequency.
        pub fn reset_and_init(&mut self, freq_mhz: u16) -> Result<(), EspError> {
            // Reset at 115200 baud.
            self.uart.change_baudrate(Hertz(BAUD_INIT))?;
            self.asic_rst.set_low()?;
            FreeRtos::delay_ms(100);
            self.asic_rst.set_high()?;
            FreeRtos::delay_ms(100);
            self.rx_len = 0;

            // Enable version rolling / init control.
            self.write_all(&build_write_reg(true, 0, REG_INIT_CONTROL, 0x0007_0000))?;
            self.write_all(&build_write_reg(true, 0, REG_MISC_CONTROL, 0xFF0F_C100))?;
            FreeRtos::delay_ms(10);

            // Put chain inactive and assign addresses to all 4 BM1370 chips.
            self.write_all(&build_chain_inactive())?;
            FreeRtos::delay_ms(5);
            for chip in 0..NUM_CHIPS {
                self.write_all(&build_set_addr(chip * CHIP_ADDR_INTERVAL))?;
                FreeRtos::delay_ms(2);
            }

            // Configure IO driver strength, core control, ticket mask, and version rolling.
            self.write_all(&build_write_reg(
                true,
                0,
                REG_IO_DRIVER_STRENGTH,
                0x0211_1111,
            ))?;
            self.write_all(&build_write_reg(true, 0, REG_CORE_REG_CTRL, 0x8000_8B00))?;
            self.write_all(&build_write_reg(true, 0, REG_TICKET_MASK, 0x0000_00FF))?;
            self.write_all(&build_write_reg(true, 0, REG_VERSION_ROLLING, 0x9000_FFFF))?;

            // Switch ASIC UART divider to 1 Mbps, then update ESP32 UART1 baud rate.
            self.write_all(&build_write_reg(true, 0, REG_FAST_UART_CFG, 0x1130_0200))?;
            FreeRtos::delay_ms(10);
            self.uart.change_baudrate(Hertz(BAUD_OPERATIONAL))?;
            FreeRtos::delay_ms(10);

            // Program target PLL frequency across all 4 chips.
            let pll = pll_reg_for_freq(freq_mhz);
            self.write_all(&build_write_reg(true, 0, REG_PLL0_PARAM, pll))?;
            FreeRtos::delay_ms(20);
            Ok(())
        }

        /// Send a mining work packet to the 4-chip BM1370 chain.
        pub fn send_work(
            &mut self,
            job_id: u8,
            version: u32,
            prev_hash: &[u8; 32],
            merkle_root: &[u8; 32],
            ntime: u32,
            nbits: u32,
        ) -> Result<(), EspError> {
            let pkt = build_work_packet(job_id, version, prev_hash, merkle_root, ntime, nbits);
            self.write_all(&pkt)
        }

        /// Non-blocking poll for a decoded `NonceHit` from UART1 RX.
        pub fn poll_nonce(&mut self) -> Option<NonceHit> {
            let mut byte = [0u8; 1];
            loop {
                match self.uart.read(&mut byte, 0) {
                    Ok(1) => {
                        let b = byte[0];
                        match self.rx_len {
                            0 => {
                                if b == RESP_PREAMBLE[0] {
                                    self.rx_buf[0] = b;
                                    self.rx_len = 1;
                                }
                            }
                            1 => {
                                if b == RESP_PREAMBLE[1] {
                                    self.rx_buf[1] = b;
                                    self.rx_len = 2;
                                } else if b == RESP_PREAMBLE[0] {
                                    self.rx_buf[0] = b;
                                    self.rx_len = 1;
                                } else {
                                    self.rx_len = 0;
                                }
                            }
                            n => {
                                self.rx_buf[n] = b;
                                self.rx_len += 1;
                                if self.rx_len == 11 {
                                    self.rx_len = 0;
                                    if let Some(hit) = parse_nonce_frame(&self.rx_buf) {
                                        return Some(hit);
                                    }
                                }
                            }
                        }
                    }
                    _ => return None,
                }
            }
        }

        fn write_all(&mut self, data: &[u8]) -> Result<(), EspError> {
            let mut offset = 0;
            while offset < data.len() {
                let n = self.uart.write(&data[offset..])?;
                if n == 0 {
                    break;
                }
                offset += n;
            }
            Ok(())
        }
    }
}

#[cfg(feature = "esp32s3")]
pub use esp32s3_driver::Bm1370Chain;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc5_known_vectors() {
        // Empty input yields init 0x1F.
        assert_eq!(crc5(&[]), 0x1F);
        // Deterministic 5-bit output range.
        let c = crc5(&[0x51, 0x09, 0x00, 0x08, 0x40, 0xA0, 0x02, 0x00]);
        assert!(c < 32);
        // Flipping any bit changes CRC5.
        let c2 = crc5(&[0x51, 0x09, 0x00, 0x08, 0x40, 0xA0, 0x02, 0x01]);
        assert_ne!(c, c2);
    }

    #[test]
    fn crc16_ccitt_false_standard_vector() {
        // Standard CRC-16/CCITT-FALSE check value for "123456789" is 0x29B1.
        assert_eq!(crc16(b"123456789"), 0x29B1);
    }

    #[test]
    fn chip_index_for_nonce_quarters() {
        assert_eq!(chip_index_for_nonce(0x0000_0000), 0);
        assert_eq!(chip_index_for_nonce(0x3FFF_FFFF), 0);
        assert_eq!(chip_index_for_nonce(0x4000_0000), 1);
        assert_eq!(chip_index_for_nonce(0x7FFF_FFFF), 1);
        assert_eq!(chip_index_for_nonce(0x8000_0000), 2);
        assert_eq!(chip_index_for_nonce(0xBFFF_FFFF), 2);
        assert_eq!(chip_index_for_nonce(0xC000_0000), 3);
        assert_eq!(chip_index_for_nonce(0xFFFF_FFFF), 3);
    }

    #[test]
    fn packet_builders_and_nonce_parser() {
        let wr = build_write_reg(true, 0, REG_PLL0_PARAM, 0x40A0_0200);
        assert_eq!(&wr[0..2], &PREAMBLE);
        assert_eq!(wr[2], 0x51);
        assert_eq!(wr[3], 9);
        assert_eq!(wr[5], REG_PLL0_PARAM);
        assert!(wr[10] < 32);

        let rd = build_read_reg(false, 0x40, REG_MISC_CONTROL);
        assert_eq!(&rd[0..2], &PREAMBLE);
        assert_eq!(rd[2], 0x42);
        assert_eq!(rd[3], 5);
        assert_eq!(rd[4], 0x40);

        let work = build_work_packet(7, 0x2000_0000, &[0x11; 32], &[0x22; 32], 1234, 5678);
        assert_eq!(&work[0..2], &PREAMBLE);
        assert_eq!(work[2], TYPE_JOB);
        assert_eq!(work[4], 7);
        let expected_crc = crc16(&work[2..86]).to_be_bytes();
        assert_eq!(&work[86..88], &expected_crc);

        let nonce = 0x8000_0042u32;
        let nb = nonce.to_le_bytes();
        let frame = [0xAA, 0x55, nb[0], nb[1], nb[2], nb[3], 0x00, 0x07, 0x12, 0x34, 0x80];
        let hit = parse_nonce_frame(&frame).expect("valid nonce frame");
        assert_eq!(
            hit,
            NonceHit {
                nonce,
                job_id: 7,
                version_bits: 0x1234,
                chip_index: 2,
            }
        );
    }
}
