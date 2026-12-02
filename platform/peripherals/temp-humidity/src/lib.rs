#![no_std]
//! Temperature and relative humidity from whichever supported sensor answers
//! on an I²C bus, such as a Grove module: a Sensirion SHT4x, SHT3x or SHTC3,
//! or an Aosong AHT10 or AHT20 (also sold as the DHT20).
//!
//! The sensor is looked for at the first sample, and again after a failed
//! one, so it can be plugged in or replaced while the repeater runs.

#[cfg(test)]
extern crate std;

use defmt::{debug, info, warn};
use embedded_hal_async::{delay::DelayNs, i2c::I2c};
use mcrs_repeater::platform::sensors::{SensorReadings, SensorValue, Sensors};

/// The SHT4x and SHT3x share these addresses.
const SHT_ADDRESSES: [u8; 2] = [0x44, 0x45];
const SHTC3_ADDRESS: u8 = 0x70;
const AHTX0_ADDRESS: u8 = 0x38;
const AHTX0_BUSY: u8 = 0x80;
const AHTX0_CALIBRATED: u8 = 0x08;
/// How many times to check for the end of an AHTx0 measurement after its 80 ms.
const AHTX0_BUSY_CHECKS: usize = 5;

/// A supported sensor, with its address where it has a choice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, defmt::Format)]
enum Chip {
    Sht4x(u8),
    Sht3x(u8),
    Shtc3,
    Ahtx0,
}

/// One measurement, in telemetry units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Measurement {
    /// Tenths of a degree Celsius.
    decicelsius: i16,
    /// Relative humidity in half percent, from 0 to 200.
    half_percent_rh: u8,
}

impl Measurement {
    fn new(decicelsius: i32, half_percent_rh: i32) -> Self {
        Self {
            decicelsius: decicelsius.clamp(i16::MIN.into(), i16::MAX.into()) as i16,
            half_percent_rh: half_percent_rh.clamp(0, 200) as u8,
        }
    }
}

/// A temperature and humidity sensor, reported on one telemetry channel.
pub struct TempHumidity<I2C, D> {
    i2c: I2C,
    delay: D,
    channel: u8,
    chip: Option<Chip>,
}

impl<I2C: I2c, D: DelayNs> TempHumidity<I2C, D> {
    pub fn new(i2c: I2C, delay: D, channel: u8) -> Self {
        Self {
            i2c,
            delay,
            channel,
            chip: None,
        }
    }

    /// Looks for a supported sensor on the bus.
    async fn detect(&mut self) -> Option<Chip> {
        // An SHT3x ignores the SHT4x's one-byte command and refuses the read
        // that follows it, so the SHT4x goes first.
        for address in SHT_ADDRESSES {
            if self.probe_sht4x(address).await {
                return Some(Chip::Sht4x(address));
            }
        }
        for address in SHT_ADDRESSES {
            if self.probe_sht3x(address).await {
                return Some(Chip::Sht3x(address));
            }
        }
        if self.probe_shtc3().await {
            return Some(Chip::Shtc3);
        }
        if self.probe_ahtx0().await {
            return Some(Chip::Ahtx0);
        }
        None
    }

    async fn measure(&mut self, chip: Chip) -> Result<Measurement, ()> {
        match chip {
            Chip::Sht4x(address) => {
                // High repeatability takes up to 8.3 ms.
                let (temperature, humidity) = self.read_words(address, &[0xfd], 10).await?;
                Ok(Measurement::new(
                    scale(temperature, 1_750, 65_535) - 450,
                    scale(humidity, 250, 65_535) - 12,
                ))
            }
            Chip::Sht3x(address) => {
                // A single shot at high repeatability, without clock
                // stretching, takes up to 15.5 ms.
                let (temperature, humidity) =
                    self.read_words(address, &[0x24, 0x00], 20).await?;
                Ok(Measurement::new(
                    scale(temperature, 1_750, 65_535) - 450,
                    scale(humidity, 200, 65_535),
                ))
            }
            Chip::Shtc3 => {
                self.wake_shtc3().await;
                // Normal mode, temperature first, without clock stretching,
                // takes up to 12.1 ms.
                let words = self.read_words(SHTC3_ADDRESS, &[0x78, 0x66], 15).await;
                self.sleep_shtc3().await;
                let (temperature, humidity) = words?;
                Ok(Measurement::new(
                    scale(temperature, 1_750, 65_536) - 450,
                    scale(humidity, 200, 65_536),
                ))
            }
            Chip::Ahtx0 => self.measure_ahtx0().await,
        }
    }

    async fn measure_ahtx0(&mut self) -> Result<Measurement, ()> {
        self.i2c
            .write(AHTX0_ADDRESS, &[0xac, 0x33, 0x00])
            .await
            .map_err(|_| ())?;
        // A measurement takes up to 80 ms.
        self.delay.delay_ms(80).await;
        let mut data = [0; 6];
        for _ in 0..AHTX0_BUSY_CHECKS {
            self.i2c
                .read(AHTX0_ADDRESS, &mut data)
                .await
                .map_err(|_| ())?;
            if data[0] & AHTX0_BUSY == 0 {
                let [_, h1, h2, h3_t1, t2, t3] = data.map(u32::from);
                let humidity = (h1 << 12) | (h2 << 4) | (h3_t1 >> 4);
                let temperature = ((h3_t1 & 0x0f) << 16) | (t2 << 8) | t3;
                return Ok(Measurement::new(
                    scale(temperature, 2_000, 1 << 20) - 500,
                    scale(humidity, 200, 1 << 20),
                ));
            }
            self.delay.delay_ms(10).await;
        }
        Err(())
    }

    /// Sends a Sensirion `command`, waits `wait_ms`, and reads two
    /// CRC-checked words.
    async fn read_words(
        &mut self,
        address: u8,
        command: &[u8],
        wait_ms: u32,
    ) -> Result<(u32, u32), ()> {
        let mut data = [0; 6];
        self.command(address, command, wait_ms, &mut data).await?;
        let first = sensirion_word(&data[..3]).ok_or(())?;
        let second = sensirion_word(&data[3..]).ok_or(())?;
        Ok((first.into(), second.into()))
    }

    async fn command(
        &mut self,
        address: u8,
        command: &[u8],
        wait_ms: u32,
        response: &mut [u8],
    ) -> Result<(), ()> {
        self.i2c.write(address, command).await.map_err(|_| ())?;
        self.delay.delay_ms(wait_ms).await;
        self.i2c.read(address, response).await.map_err(|_| ())
    }

    /// Reads the serial number. Only an SHT4x takes a one-byte command.
    async fn probe_sht4x(&mut self, address: u8) -> bool {
        self.read_words(address, &[0x89], 10).await.is_ok()
    }

    /// Reads the status register.
    async fn probe_sht3x(&mut self, address: u8) -> bool {
        let mut status = [0; 3];
        self.command(address, &[0xf3, 0x2d], 2, &mut status)
            .await
            .is_ok()
            && sensirion_word(&status).is_some()
    }

    /// Reads the ID register.
    async fn probe_shtc3(&mut self) -> bool {
        self.wake_shtc3().await;
        let mut id = [0; 3];
        let found = self
            .command(SHTC3_ADDRESS, &[0xef, 0xc8], 1, &mut id)
            .await
            .is_ok()
            && sensirion_word(&id).is_some_and(|id| id & 0x083f == 0x0807);
        if found {
            self.sleep_shtc3().await;
        }
        found
    }

    async fn wake_shtc3(&mut self) {
        // An SHTC3 that is already awake may refuse this; the next command
        // shows whether it is there.
        let _ = self.i2c.write(SHTC3_ADDRESS, &[0x35, 0x17]).await;
        self.delay.delay_us(240).await;
    }

    /// Asleep, the SHTC3 draws under 1 µA instead of 45 µA.
    async fn sleep_shtc3(&mut self) {
        let _ = self.i2c.write(SHTC3_ADDRESS, &[0xb0, 0x98]).await;
    }

    async fn probe_ahtx0(&mut self) -> bool {
        let Ok(status) = self.ahtx0_status().await else {
            return false;
        };
        if status & AHTX0_CALIBRATED == 0 {
            // The AHT20 and DHT20 load their calibration with 0xBE, the AHT10
            // with 0xE1.
            if self
                .i2c
                .write(AHTX0_ADDRESS, &[0xbe, 0x08, 0x00])
                .await
                .is_err()
            {
                let _ = self.i2c.write(AHTX0_ADDRESS, &[0xe1, 0x08, 0x00]).await;
            }
            self.delay.delay_ms(10).await;
        }
        self.ahtx0_status()
            .await
            .is_ok_and(|status| status & AHTX0_CALIBRATED != 0)
    }

    async fn ahtx0_status(&mut self) -> Result<u8, ()> {
        let mut status = [0];
        self.i2c
            .read(AHTX0_ADDRESS, &mut status)
            .await
            .map_err(|_| ())?;
        Ok(status[0])
    }
}

impl<I2C: I2c, D: DelayNs> Sensors for TempHumidity<I2C, D> {
    async fn sample(&mut self, readings: &mut SensorReadings) {
        let chip = match self.chip {
            Some(chip) => chip,
            None => {
                let Some(chip) = self.detect().await else {
                    debug!("Temperature/humidity: no sensor found");
                    return;
                };
                info!("Temperature/humidity: found {}", chip);
                self.chip = Some(chip);
                chip
            }
        };
        match self.measure(chip).await {
            Ok(measurement) => {
                readings.push(
                    self.channel,
                    SensorValue::Temperature(measurement.decicelsius),
                );
                readings.push(
                    self.channel,
                    SensorValue::RelativeHumidity(measurement.half_percent_rh),
                );
            }
            Err(()) => {
                warn!("Temperature/humidity: {} reading failed", chip);
                // Look for the sensor again next time, in case it was replaced.
                self.chip = None;
            }
        }
    }
}

/// `raw / full_scale * span`, to the nearest whole number.
fn scale(raw: u32, span: u32, full_scale: u32) -> i32 {
    let full_scale = u64::from(full_scale);
    ((u64::from(raw) * u64::from(span) + full_scale / 2) / full_scale) as i32
}

/// A big-endian word and its CRC, as Sensirion sensors send each word.
fn sensirion_word(bytes: &[u8]) -> Option<u16> {
    let &[msb, lsb, crc] = bytes else {
        return None;
    };
    (crc8(&[msb, lsb]) == crc).then_some(u16::from_be_bytes([msb, lsb]))
}

/// CRC-8 with polynomial 0x31 and initial value 0xFF, as Sensirion uses.
fn crc8(bytes: &[u8]) -> u8 {
    let mut crc = 0xff;
    for &byte in bytes {
        crc ^= byte;
        for _ in 0..8 {
            crc = if crc & 0x80 == 0 {
                crc << 1
            } else {
                (crc << 1) ^ 0x31
            };
        }
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;
    use embedded_hal_async::i2c::{ErrorKind, ErrorType, NoAcknowledgeSource, Operation};
    use mcrs_repeater::platform::sensors::SensorReading;
    use std::{vec, vec::Vec};

    /// A sensor that answers known commands with fixed data.
    struct FakeSensor {
        address: u8,
        /// What a read returns with no command pending, like an AHTx0's status.
        idle: Option<Vec<u8>>,
        responses: Vec<(Vec<u8>, Vec<u8>)>,
        pending: Option<Vec<u8>>,
    }

    impl FakeSensor {
        fn new(address: u8, responses: Vec<(Vec<u8>, Vec<u8>)>) -> Self {
            Self {
                address,
                idle: None,
                responses,
                pending: None,
            }
        }
    }

    impl ErrorType for FakeSensor {
        type Error = ErrorKind;
    }

    impl I2c for FakeSensor {
        async fn transaction(
            &mut self,
            address: u8,
            operations: &mut [Operation<'_>],
        ) -> Result<(), ErrorKind> {
            let nack = ErrorKind::NoAcknowledge(NoAcknowledgeSource::Address);
            if address != self.address {
                return Err(nack);
            }
            for operation in operations {
                match operation {
                    // Unknown commands are acknowledged and ignored.
                    Operation::Write(command) => {
                        self.pending = self
                            .responses
                            .iter()
                            .find(|(known, _)| known.as_slice() == *command)
                            .map(|(_, response)| response.clone());
                    }
                    // With nothing to send, the sensor refuses the read.
                    Operation::Read(buffer) => {
                        let data = self
                            .pending
                            .take()
                            .or_else(|| self.idle.clone())
                            .ok_or(nack)?;
                        let len = buffer.len();
                        buffer.copy_from_slice(&data[..len]);
                    }
                }
            }
            Ok(())
        }
    }

    struct NoDelay;

    impl DelayNs for NoDelay {
        async fn delay_ns(&mut self, _: u32) {}
    }

    /// Words as a Sensirion sensor sends them, each followed by its CRC.
    fn sensirion(words: &[u16]) -> Vec<u8> {
        words
            .iter()
            .flat_map(|word| {
                let [msb, lsb] = word.to_be_bytes();
                [msb, lsb, crc8(&[msb, lsb])]
            })
            .collect()
    }

    /// 25.0 °C, and 56.5% on an SHT4x or 50% on the others
    const MEASUREMENT: [u16; 2] = [0x6666, 0x8000];

    fn sht4x(address: u8) -> FakeSensor {
        FakeSensor::new(
            address,
            vec![
                (vec![0x89], sensirion(&[0x1234, 0x5678])),
                (vec![0xfd], sensirion(&MEASUREMENT)),
            ],
        )
    }

    fn sht3x(address: u8) -> FakeSensor {
        FakeSensor::new(
            address,
            vec![
                (vec![0xf3, 0x2d], sensirion(&[0x8010])),
                (vec![0x24, 0x00], sensirion(&MEASUREMENT)),
            ],
        )
    }

    fn shtc3() -> FakeSensor {
        FakeSensor::new(
            SHTC3_ADDRESS,
            vec![
                (vec![0xef, 0xc8], sensirion(&[0x0887])),
                (vec![0x78, 0x66], sensirion(&MEASUREMENT)),
            ],
        )
    }

    /// 50% and 30.0 °C
    fn ahtx0() -> FakeSensor {
        FakeSensor {
            idle: Some(vec![0x18]),
            ..FakeSensor::new(
                AHTX0_ADDRESS,
                vec![(
                    vec![0xac, 0x33, 0x00],
                    vec![0x18, 0x80, 0x00, 0x06, 0x66, 0x66],
                )],
            )
        }
    }

    fn sample(sensor: &mut TempHumidity<FakeSensor, NoDelay>) -> Vec<SensorReading> {
        let mut readings = SensorReadings::default();
        embassy_futures::block_on(sensor.sample(&mut readings));
        readings.iter().copied().collect()
    }

    fn readings(decicelsius: i16, half_percent_rh: u8) -> [SensorReading; 2] {
        [
            SensorReading {
                channel: 2,
                value: SensorValue::Temperature(decicelsius),
            },
            SensorReading {
                channel: 2,
                value: SensorValue::RelativeHumidity(half_percent_rh),
            },
        ]
    }

    #[test]
    fn finds_each_sensor_and_converts_its_units() {
        for (fake, chip, expected) in [
            (sht4x(0x44), Chip::Sht4x(0x44), readings(250, 113)),
            (sht4x(0x45), Chip::Sht4x(0x45), readings(250, 113)),
            (sht3x(0x44), Chip::Sht3x(0x44), readings(250, 100)),
            (sht3x(0x45), Chip::Sht3x(0x45), readings(250, 100)),
            (shtc3(), Chip::Shtc3, readings(250, 100)),
            (ahtx0(), Chip::Ahtx0, readings(300, 100)),
        ] {
            let mut sensor = TempHumidity::new(fake, NoDelay, 2);
            assert_eq!(sample(&mut sensor), expected, "{chip:?}");
            assert_eq!(sensor.chip, Some(chip));
        }
    }

    #[test]
    fn an_empty_bus_reports_nothing() {
        let mut sensor = TempHumidity::new(FakeSensor::new(0x10, Vec::new()), NoDelay, 2);
        assert!(sample(&mut sensor).is_empty());
        assert_eq!(sensor.chip, None);
    }

    #[test]
    fn a_failed_reading_is_dropped_and_the_sensor_found_again() {
        let mut sensor = TempHumidity::new(sht4x(0x44), NoDelay, 2);
        sensor.i2c.responses[1].1[2] ^= 0xff;
        assert!(sample(&mut sensor).is_empty());
        assert_eq!(sensor.chip, None);
        sensor.i2c.responses[1].1[2] ^= 0xff;
        assert_eq!(sample(&mut sensor), readings(250, 113));
    }

    #[test]
    fn conversions_round_and_clamp() {
        assert_eq!(crc8(&[0xbe, 0xef]), 0x92);
        // 0% and 100% on an SHT4x lie beyond its raw range.
        assert_eq!(Measurement::new(-450, scale(0, 250, 65_535) - 12).half_percent_rh, 0);
        assert_eq!(
            Measurement::new(1_300, scale(65_535, 250, 65_535) - 12).half_percent_rh,
            200
        );
        assert_eq!(Measurement::new(i32::MIN, 0).decicelsius, i16::MIN);
    }
}
