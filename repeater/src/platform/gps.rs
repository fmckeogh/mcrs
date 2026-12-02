//! Positions from a GPS receiver. A board with one runs it in a task of its
//! own, alongside [`crate::Repeater::run`], and reports each fix to
//! [`crate::app::AppContext::report_gps_fix`].
use super::sensors::SensorValue;

/// The largest altitude a Cayenne LPP GPS reading holds, in centimetres.
const LPP_ALTITUDE_LIMIT: i32 = (1 << 23) - 1;

/// A position, and the time the receiver computed it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpsFix {
    pub latitude_microdegrees: i32,
    pub longitude_microdegrees: i32,
    /// Height above mean sea level in centimetres, if the receiver reported it.
    pub altitude_centimetres: Option<i32>,
    /// Satellites used for the fix, if the receiver reported them.
    pub satellites: Option<u8>,
    /// Unix time in seconds.
    pub unix_seconds: u32,
}

impl GpsFix {
    /// The position as a telemetry reading, in 0.0001° and 0.01 m. A missing
    /// altitude reads as zero.
    pub fn sensor_value(&self) -> SensorValue {
        SensorValue::Gps([
            ten_thousandths(self.latitude_microdegrees),
            ten_thousandths(self.longitude_microdegrees),
            self.altitude_centimetres
                .unwrap_or(0)
                .clamp(-LPP_ALTITUDE_LIMIT - 1, LPP_ALTITUDE_LIMIT),
        ])
    }
}

/// What the board's receiver is doing, for the `gps` command.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpsStatus {
    /// The receiver is powered, taking a fix.
    pub powered: bool,
    /// The receiver has sent valid data since it was last powered on.
    pub receiving: bool,
    /// The latest fix, and the uptime in milliseconds when it arrived.
    pub last_fix: Option<(GpsFix, u64)>,
}

/// Rounds halves away from zero.
fn ten_thousandths(microdegrees: i32) -> i32 {
    (microdegrees + if microdegrees < 0 { -50 } else { 50 }) / 100
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::sensors::SensorReadings;

    #[test]
    fn lpp_reading_rounds_to_ten_thousandths_and_limits_altitude() {
        let fix = GpsFix {
            latitude_microdegrees: 51_494_750,
            longitude_microdegrees: -135_250,
            altitude_centimetres: Some(3_520),
            satellites: Some(9),
            unix_seconds: 1_796_121_912,
        };
        assert_eq!(
            fix.sensor_value(),
            SensorValue::Gps([514_948, -1_353, 3_520])
        );
        let high = GpsFix {
            altitude_centimetres: Some(i32::MAX),
            ..fix
        };
        assert_eq!(
            high.sensor_value(),
            SensorValue::Gps([514_948, -1_353, 8_388_607])
        );
        let extreme = GpsFix {
            latitude_microdegrees: -90_000_000,
            longitude_microdegrees: 180_000_000,
            altitude_centimetres: None,
            ..fix
        };
        assert_eq!(
            extreme.sensor_value(),
            SensorValue::Gps([-900_000, 1_800_000, 0])
        );
        let mut readings = SensorReadings::default();
        assert!(readings.push(1, extreme.sensor_value()));
    }
}
