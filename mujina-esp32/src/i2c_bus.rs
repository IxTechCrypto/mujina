//! ESP-IDF I2C0 hardware driver for NerdQX Rev 1.0 (TPS53647, TMP451 mux, TMP1075, EMC2302).

use esp_idf_svc::hal::delay::FreeRtos;
use esp_idf_svc::hal::gpio::{Gpio10, Gpio11, Gpio13, Gpio2, Gpio3, Gpio43, Gpio44, Input, Output, PinDriver};
use esp_idf_svc::hal::i2c::{I2cConfig, I2cDriver, I2C0};
use esp_idf_svc::hal::peripheral::Peripheral;
use esp_idf_svc::hal::units::Hertz;
use esp_idf_svc::sys::EspError;

use crate::hw_pins::{
    ADDR_EMC2302, ADDR_TMP1075, ADDR_TMP451, ADDR_TPS53647, I2C0_SCL, I2C0_SDA, LDO_EN, PWR_EN,
    TMUX_A0, TMUX_A1, VR_RDY,
};

// Compile-time guard tying concrete GPIO types to crate::hw_pins constants.
const _: () = {
    assert!(I2C0_SDA == 44);
    assert!(I2C0_SCL == 43);
    assert!(TMUX_A0 == 2);
    assert!(TMUX_A1 == 3);
    assert!(PWR_EN == 10);
    assert!(VR_RDY == 11);
    assert!(LDO_EN == 13);
};

const I2C_TIMEOUT_TICKS: u32 = 50;

// TPS53647 PMBus command codes.
const PMBUS_VOUT_MODE: u8 = 0x20;
const PMBUS_VOUT_COMMAND: u8 = 0x21;
const PMBUS_READ_VIN: u8 = 0x88;
const PMBUS_READ_IIN: u8 = 0x89;
const PMBUS_READ_VOUT: u8 = 0x8B;
const PMBUS_READ_IOUT: u8 = 0x8C;
const PMBUS_READ_TEMP1: u8 = 0x8D;
const PMBUS_READ_PIN: u8 = 0x97;

// TMP451 remote die temperature registers.
const TMP451_REG_REMOTE_HI: u8 = 0x01;
const TMP451_REG_REMOTE_LO: u8 = 0x10;

// TMP1075 temperature register.
const TMP1075_REG_TEMP: u8 = 0x00;

// EMC2302 fan drive and tach registers.
const EMC2302_FAN1_DRIVE: u8 = 0x30;
const EMC2302_FAN2_DRIVE: u8 = 0x40;
const EMC2302_FAN1_TACH_HI: u8 = 0x3E;
const EMC2302_FAN1_TACH_LO: u8 = 0x3F;
const EMC2302_FAN2_TACH_HI: u8 = 0x4E;
const EMC2302_FAN2_TACH_LO: u8 = 0x4F;

/// Decoded telemetry snapshot from the TPS53647 VR controller.
#[derive(Debug, Clone, Copy, Default)]
pub struct Tps53647Telemetry {
    pub vin_v: f32,
    pub iin_a: f32,
    pub pin_w: f32,
    pub vout_v: f32,
    pub iout_a: f32,
    pub vr_temp_c: f32,
}

/// NerdQX Rev 1.0 I2C0 bus + TMUX1204 selector + power rail control GPIOs.
pub struct NerdqxI2c<'d> {
    i2c: I2cDriver<'d>,
    tmux_a0: PinDriver<'d, Gpio2, Output>,
    tmux_a1: PinDriver<'d, Gpio3, Output>,
    pwr_en: PinDriver<'d, Gpio10, Output>,
    ldo_en: PinDriver<'d, Gpio13, Output>,
    vr_rdy: PinDriver<'d, Gpio11, Input>,
}

impl<'d> NerdqxI2c<'d> {
    /// Initialize I2C0 at 400 kHz and configure TMUX / power-rail GPIOs (rails default off).
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        i2c0: impl Peripheral<P = I2C0> + 'd,
        sda: impl Peripheral<P = Gpio44> + 'd,
        scl: impl Peripheral<P = Gpio43> + 'd,
        tmux_a0: impl Peripheral<P = Gpio2> + 'd,
        tmux_a1: impl Peripheral<P = Gpio3> + 'd,
        pwr_en: impl Peripheral<P = Gpio10> + 'd,
        ldo_en: impl Peripheral<P = Gpio13> + 'd,
        vr_rdy: impl Peripheral<P = Gpio11> + 'd,
    ) -> Result<Self, EspError> {
        let cfg = I2cConfig::new().baudrate(Hertz(400_000));
        let i2c = I2cDriver::new(i2c0, sda, scl, &cfg)?;

        let mut tmux_a0 = PinDriver::output(tmux_a0)?;
        let mut tmux_a1 = PinDriver::output(tmux_a1)?;
        let mut pwr_en = PinDriver::output(pwr_en)?;
        let mut ldo_en = PinDriver::output(ldo_en)?;
        let vr_rdy = PinDriver::input(vr_rdy)?;

        tmux_a0.set_low()?;
        tmux_a1.set_low()?;
        pwr_en.set_low()?;
        ldo_en.set_low()?;

        Ok(Self {
            i2c,
            tmux_a0,
            tmux_a1,
            pwr_en,
            ldo_en,
            vr_rdy,
        })
    }

    /// Enable or disable main buck power (`PWR_EN`).
    pub fn set_pwr_en(&mut self, on: bool) -> Result<(), EspError> {
        if on {
            self.pwr_en.set_high()
        } else {
            self.pwr_en.set_low()
        }
    }

    /// Enable or disable ASIC LDO rail (`LDO_EN`).
    pub fn set_ldo_en(&mut self, on: bool) -> Result<(), EspError> {
        if on {
            self.ldo_en.set_high()
        } else {
            self.ldo_en.set_low()
        }
    }

    /// Read VR power-good status (`VR_RDY`).
    pub fn is_vr_ready(&self) -> bool {
        self.vr_rdy.is_high()
    }

    /// Read all core telemetry registers from the TPS53647 (`0x71`).
    pub fn read_tps53647(&mut self) -> Result<Tps53647Telemetry, EspError> {
        let vin_v = decode_linear11(self.read_u16_le(ADDR_TPS53647, PMBUS_READ_VIN)?);
        let iin_a = decode_linear11(self.read_u16_le(ADDR_TPS53647, PMBUS_READ_IIN)?);
        let pin_w = decode_linear11(self.read_u16_le(ADDR_TPS53647, PMBUS_READ_PIN)?);
        let iout_a = decode_linear11(self.read_u16_le(ADDR_TPS53647, PMBUS_READ_IOUT)?);
        let vr_temp_c = decode_linear11(self.read_u16_le(ADDR_TPS53647, PMBUS_READ_TEMP1)?);

        // VOUT_MODE low 5 bits hold the signed Linear16 exponent (default -9 on TPS53647).
        let vout_exp = self
            .read_u8(ADDR_TPS53647, PMBUS_VOUT_MODE)
            .map(|m| (((m & 0x1F) << 3) as i8 >> 3) as i32)
            .unwrap_or(-9);
        let vout_raw = self.read_u16_le(ADDR_TPS53647, PMBUS_READ_VOUT)?;
        let vout_v = ldexp_f32(vout_raw as f32, vout_exp);

        Ok(Tps53647Telemetry {
            vin_v,
            iin_a,
            pin_w,
            vout_v,
            iout_a,
            vr_temp_c,
        })
    }

    /// Set TPS53647 core voltage in millivolts via PMBus `VOUT_COMMAND` (VR12 5 mV VID step).
    pub fn set_vcore_mv(&mut self, mv: u16) -> Result<(), EspError> {
        let clamped = mv.clamp(900, 1400);
        let vid = (((clamped - 250) / 5) + 1).min(255) as u8;
        self.write_u16_le(ADDR_TPS53647, PMBUS_VOUT_COMMAND, vid as u16)
    }

    /// Select each TMUX1204 channel (0..4), settle 2 ms, and read TMP451 remote die temp (°C).
    pub fn read_all_asic_temps(&mut self) -> [Option<f32>; 4] {
        let mut temps = [None; 4];
        for (ch, slot) in temps.iter_mut().enumerate() {
            if self.select_tmux(ch as u8).is_err() {
                continue;
            }
            FreeRtos::delay_ms(2);
            if let (Ok(hi), Ok(lo)) = (
                self.read_u8(ADDR_TMP451, TMP451_REG_REMOTE_HI),
                self.read_u8(ADDR_TMP451, TMP451_REG_REMOTE_LO),
            ) {
                let c = (hi as i8) as f32 + ((lo >> 4) as f32) * 0.0625;
                *slot = Some(c);
            }
        }
        temps
    }

    /// Read both TMP1075 board temperature sensors (`0x48`, `0x49`) in °C.
    pub fn read_board_temps(&mut self) -> [Option<f32>; 2] {
        let mut temps = [None; 2];
        for (i, &addr) in ADDR_TMP1075.iter().enumerate() {
            if let Ok(raw) = self.read_u16_be(addr, TMP1075_REG_TEMP) {
                temps[i] = Some(((raw as i16) >> 4) as f32 * 0.0625);
            }
        }
        temps
    }

    /// Set EMC2302 (`0x2E`) PWM duty cycle (0..=100%) on both fan channels.
    pub fn set_fan_duty(&mut self, pct: u8) -> Result<(), EspError> {
        let drive = ((pct.min(100) as u16 * 255) / 100) as u8;
        self.write_u8(ADDR_EMC2302, EMC2302_FAN1_DRIVE, drive)?;
        self.write_u8(ADDR_EMC2302, EMC2302_FAN2_DRIVE, drive)
    }

    /// Read EMC2302 (`0x2E`) tachometer RPMs for both fan channels.
    pub fn read_fan_rpms(&mut self) -> [Option<u16>; 2] {
        let regs = [
            (EMC2302_FAN1_TACH_HI, EMC2302_FAN1_TACH_LO),
            (EMC2302_FAN2_TACH_HI, EMC2302_FAN2_TACH_LO),
        ];
        let mut rpms = [None; 2];
        for (i, &(hi_reg, lo_reg)) in regs.iter().enumerate() {
            if let (Ok(hi), Ok(lo)) = (
                self.read_u8(ADDR_EMC2302, hi_reg),
                self.read_u8(ADDR_EMC2302, lo_reg),
            ) {
                let count = ((hi as u16) << 5) | ((lo as u16) >> 3);
                let rpm = if count == 0 || count >= 0x1FFF {
                    0
                } else {
                    (3_932_160u32 / count as u32).min(u16::MAX as u32) as u16
                };
                rpms[i] = Some(rpm);
            }
        }
        rpms
    }

    fn select_tmux(&mut self, ch: u8) -> Result<(), EspError> {
        if (ch & 0x01) != 0 {
            self.tmux_a0.set_high()?;
        } else {
            self.tmux_a0.set_low()?;
        }
        if (ch & 0x02) != 0 {
            self.tmux_a1.set_high()?;
        } else {
            self.tmux_a1.set_low()?;
        }
        Ok(())
    }

    fn read_u8(&mut self, addr: u8, reg: u8) -> Result<u8, EspError> {
        let mut buf = [0u8; 1];
        self.i2c.write_read(addr, &[reg], &mut buf, I2C_TIMEOUT_TICKS)?;
        Ok(buf[0])
    }

    fn write_u8(&mut self, addr: u8, reg: u8, val: u8) -> Result<(), EspError> {
        self.i2c.write(addr, &[reg, val], I2C_TIMEOUT_TICKS)
    }

    fn read_u16_le(&mut self, addr: u8, reg: u8) -> Result<u16, EspError> {
        let mut buf = [0u8; 2];
        self.i2c.write_read(addr, &[reg], &mut buf, I2C_TIMEOUT_TICKS)?;
        Ok(u16::from_le_bytes(buf))
    }

    fn read_u16_be(&mut self, addr: u8, reg: u8) -> Result<u16, EspError> {
        let mut buf = [0u8; 2];
        self.i2c.write_read(addr, &[reg], &mut buf, I2C_TIMEOUT_TICKS)?;
        Ok(u16::from_be_bytes(buf))
    }

    fn write_u16_le(&mut self, addr: u8, reg: u8, val: u16) -> Result<(), EspError> {
        let [lo, hi] = val.to_le_bytes();
        self.i2c.write(addr, &[reg, lo, hi], I2C_TIMEOUT_TICKS)
    }
}

/// Decode a PMBus LINEAR11 16-bit word (`exp[15:11]` signed, `mant[10:0]` signed).
#[inline]
fn decode_linear11(raw: u16) -> f32 {
    let exp = ((raw as i16) >> 11) as i32;
    let mant = (((raw << 5) as i16) >> 5) as i32;
    ldexp_f32(mant as f32, exp)
}

/// `no_std`-safe `val * 2^exp`.
#[inline]
fn ldexp_f32(mut val: f32, exp: i32) -> f32 {
    if exp >= 0 {
        for _ in 0..exp {
            val *= 2.0;
        }
    } else {
        for _ in 0..(-exp) {
            val *= 0.5;
        }
    }
    val
}
