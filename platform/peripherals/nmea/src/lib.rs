#![no_std]
//! Fixes from the NMEA 0183 sentences that GPS receivers such as the Quectel
//! L76K send. Each RMC sentence that reports a fix gives one, with the
//! altitude and satellite count from the GGA sentence for the same moment.
//! Other sentences, and any with a bad checksum, are skipped.

#[cfg(test)]
extern crate std;

use mcrs_repeater::platform::gps::GpsFix;

/// NMEA allows 82 characters, including `$` and CRLF, but some receivers send more.
const MAX_SENTENCE_LEN: usize = 120;
/// 2025-01-01. Earlier dates come from a receiver that has lost track of the
/// GPS week number, so they are never used.
const MIN_UNIX_SECONDS: u64 = 1_735_689_600;
/// The GGA and RMC sentences for one fix carry the same time. Receivers send
/// them in either order, so a GGA from up to this long before also counts.
const MAX_GGA_AGE_MS: u32 = 2_000;
const MS_PER_DAY: u32 = 86_400_000;

/// Assembles fixes from a receiver's output, one byte at a time.
pub struct NmeaParser {
    sentence: [u8; MAX_SENTENCE_LEN],
    len: usize,
    in_sentence: bool,
    gga: Option<Gga>,
    sentences: u32,
}

#[derive(Clone, Copy)]
struct Gga {
    time_of_day_ms: u32,
    altitude_centimetres: Option<i32>,
    satellites: Option<u8>,
}

struct Rmc {
    time_of_day_ms: u32,
    latitude_microdegrees: i32,
    longitude_microdegrees: i32,
    unix_seconds: u32,
}

impl NmeaParser {
    pub const fn new() -> Self {
        Self {
            sentence: [0; MAX_SENTENCE_LEN],
            len: 0,
            in_sentence: false,
            gga: None,
            sentences: 0,
        }
    }

    /// How many sentences of any type have arrived with a valid checksum.
    pub fn sentences(&self) -> u32 {
        self.sentences
    }

    /// Takes the next byte from the receiver, and returns a fix if the byte
    /// completes one.
    pub fn push(&mut self, byte: u8) -> Option<GpsFix> {
        match byte {
            b'$' => {
                self.in_sentence = true;
                self.len = 0;
            }
            b'\r' | b'\n' if self.in_sentence => {
                self.in_sentence = false;
                return self.finish_sentence();
            }
            b' '..=b'~' if self.in_sentence => match self.sentence.get_mut(self.len) {
                Some(slot) => {
                    *slot = byte;
                    self.len += 1;
                }
                // Too long to be NMEA
                None => self.in_sentence = false,
            },
            // Other control characters, and binary data, end any sentence.
            _ => self.in_sentence = false,
        }
        None
    }

    fn finish_sentence(&mut self) -> Option<GpsFix> {
        let body = checked_body(&self.sentence[..self.len])?;
        self.sentences = self.sentences.saturating_add(1);
        let mut fields = body.split(|&byte| byte == b',');
        // A two-letter talker, such as GP or GN, then the sentence type
        match fields.next()? {
            [_, _, b'G', b'G', b'A'] => {
                self.gga = parse_gga(fields);
                None
            }
            [_, _, b'R', b'M', b'C'] => {
                let rmc = parse_rmc(fields)?;
                let gga = self.gga.filter(|gga| {
                    time_difference_ms(gga.time_of_day_ms, rmc.time_of_day_ms) <= MAX_GGA_AGE_MS
                });
                Some(GpsFix {
                    latitude_microdegrees: rmc.latitude_microdegrees,
                    longitude_microdegrees: rmc.longitude_microdegrees,
                    altitude_centimetres: gga.and_then(|gga| gga.altitude_centimetres),
                    satellites: gga.and_then(|gga| gga.satellites),
                    unix_seconds: rmc.unix_seconds,
                })
            }
            _ => None,
        }
    }
}

impl Default for NmeaParser {
    fn default() -> Self {
        Self::new()
    }
}

/// The text between `$` and `*`, if the two hex digits after `*` are its checksum.
fn checked_body(sentence: &[u8]) -> Option<&[u8]> {
    let star = sentence.iter().rposition(|&byte| byte == b'*')?;
    let (body, checksum) = sentence.split_at(star);
    let &[_, high, low] = checksum else {
        return None;
    };
    let expected = (hex_digit(high)? << 4) | hex_digit(low)?;
    (body.iter().fold(0, |sum, byte| sum ^ byte) == expected).then_some(body)
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

/// `time,status,latitude,N|S,longitude,E|W,speed,course,date,variation,E|W,mode,…`
fn parse_rmc<'a>(mut fields: impl Iterator<Item = &'a [u8]>) -> Option<Rmc> {
    let time = fields.next()?;
    let status = fields.next()?;
    let latitude = fields.next()?;
    let north_south = fields.next()?;
    let longitude = fields.next()?;
    let east_west = fields.next()?;
    let date = fields.nth(2)?;
    // NMEA 2.3 added the mode. "No fix" and dead-reckoning estimates are no use.
    let mode = fields.nth(2);
    if status != b"A" || matches!(mode, Some(b"N" | b"E")) {
        return None;
    }
    let time_of_day_ms = parse_time_of_day_ms(time)?;
    let unix_seconds =
        u64::from(parse_date_days(date)?) * 86_400 + u64::from(time_of_day_ms / 1_000);
    if unix_seconds < MIN_UNIX_SECONDS {
        return None;
    }
    Some(Rmc {
        time_of_day_ms,
        latitude_microdegrees: parse_coordinate(latitude, north_south, 2, 90, b'N', b'S')?,
        longitude_microdegrees: parse_coordinate(longitude, east_west, 3, 180, b'E', b'W')?,
        unix_seconds: u32::try_from(unix_seconds).ok()?,
    })
}

/// `time,latitude,N|S,longitude,E|W,quality,satellites,hdop,altitude,M,…`
fn parse_gga<'a>(mut fields: impl Iterator<Item = &'a [u8]>) -> Option<Gga> {
    let time_of_day_ms = parse_time_of_day_ms(fields.next()?)?;
    // Quality 0 is no fix.
    if parse_digits(fields.nth(4)?)? == 0 {
        return None;
    }
    let satellites = fields
        .next()
        .and_then(parse_digits)
        .and_then(|count| u8::try_from(count).ok());
    let altitude_centimetres = fields.nth(1).and_then(parse_centimetres);
    Some(Gga {
        time_of_day_ms,
        altitude_centimetres,
        satellites,
    })
}

/// Milliseconds since midnight from `hhmmss` and any fraction of a second.
fn parse_time_of_day_ms(field: &[u8]) -> Option<u32> {
    let (whole, fraction) = split_decimal(field);
    if whole.len() != 6 {
        return None;
    }
    let hours = parse_digits(&whole[..2])?;
    let minutes = parse_digits(&whole[2..4])?;
    let seconds = parse_digits(&whole[4..])?;
    // 60 is a leap second.
    if hours > 23 || minutes > 59 || seconds > 60 {
        return None;
    }
    Some(((hours * 60 + minutes) * 60 + seconds) * 1_000 + parse_fraction(fraction, 3)?)
}

/// Days since 1970 from `ddmmyy`, in the years 2000 to 2099.
fn parse_date_days(field: &[u8]) -> Option<u32> {
    if field.len() != 6 {
        return None;
    }
    let day = parse_digits(&field[..2])?;
    let month = parse_digits(&field[2..4])?;
    let year = 2_000 + parse_digits(&field[4..])?;
    if !(1..=12).contains(&month) || !(1..=days_in_month(year, month)).contains(&day) {
        return None;
    }
    Some(days_from_civil(year, month, day))
}

fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        // Every fourth year from 2000 to 2099 is a leap year.
        2 if year.is_multiple_of(4) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days from 1970-01-01 to a later date in the Gregorian calendar.
fn days_from_civil(year: u32, month: u32, day: u32) -> u32 {
    // Count years from March, so that the leap day ends the year.
    let year = if month <= 2 { year - 1 } else { year };
    let era = year / 400;
    let year_of_era = year % 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Microdegrees from `ddmm.mmmm`, where the degrees have `degree_digits`
/// digits, negative in the `negative` hemisphere.
fn parse_coordinate(
    field: &[u8],
    hemisphere: &[u8],
    degree_digits: usize,
    max_degrees: u32,
    positive: u8,
    negative: u8,
) -> Option<i32> {
    let (whole, fraction) = split_decimal(field);
    if whole.len() != degree_digits + 2 {
        return None;
    }
    let degrees = parse_digits(&whole[..degree_digits])?;
    let minutes = parse_digits(&whole[degree_digits..])?;
    if minutes >= 60 {
        return None;
    }
    let micro_minutes = u64::from(minutes) * 1_000_000 + u64::from(parse_fraction(fraction, 6)?);
    let microdegrees = u64::from(degrees) * 1_000_000 + (micro_minutes + 30) / 60;
    if microdegrees > u64::from(max_degrees) * 1_000_000 {
        return None;
    }
    let microdegrees = microdegrees as i32;
    match hemisphere {
        [byte] if *byte == positive => Some(microdegrees),
        [byte] if *byte == negative => Some(-microdegrees),
        _ => None,
    }
}

/// Centimetres from metres, such as `-12.5`.
fn parse_centimetres(field: &[u8]) -> Option<i32> {
    let (negative, metres) = match field.strip_prefix(b"-") {
        Some(metres) => (true, metres),
        None => (false, field),
    };
    let (whole, fraction) = split_decimal(metres);
    let centimetres = parse_digits(whole)?
        .checked_mul(100)?
        .checked_add(parse_fraction(fraction, 2)?)?;
    let centimetres = i32::try_from(centimetres).ok()?;
    Some(if negative { -centimetres } else { centimetres })
}

/// The parts before and after any decimal point.
fn split_decimal(field: &[u8]) -> (&[u8], &[u8]) {
    match field.iter().position(|&byte| byte == b'.') {
        Some(point) => (&field[..point], &field[point + 1..]),
        None => (field, &field[..0]),
    }
}

/// A whole number of one to nine digits.
fn parse_digits(field: &[u8]) -> Option<u32> {
    if field.is_empty() || field.len() > 9 {
        return None;
    }
    field.iter().try_fold(0, |value: u32, &byte| {
        byte.is_ascii_digit()
            .then(|| value * 10 + u32::from(byte - b'0'))
    })
}

/// The first `places` digits after a decimal point, as a whole number: `5` to
/// three places is 500. Later digits must still be digits, but are dropped.
fn parse_fraction(fraction: &[u8], places: usize) -> Option<u32> {
    if !fraction.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some((0..places).fold(0, |value, index| {
        value * 10 + fraction.get(index).map_or(0, |&byte| u32::from(byte - b'0'))
    }))
}

/// How far apart two times of day are, across midnight if that is closer.
fn time_difference_ms(a: u32, b: u32) -> u32 {
    let difference = a.abs_diff(b);
    difference.min(MS_PER_DAY.saturating_sub(difference))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{format, string::String, vec::Vec};

    const GGA: &str = "GNGGA,104512.000,5129.6832,N,00008.1167,W,1,09,1.02,35.2,M,47.0,M,,";
    const GSA: &str = "GNGSA,A,3,10,12,15,18,23,24,25,32,,,,,1.71,1.02,1.37,1";
    const RMC: &str = "GNRMC,104512.000,A,5129.6832,N,00008.1167,W,0.12,0.00,011226,,,A,V";
    const FIX: GpsFix = GpsFix {
        latitude_microdegrees: 51_494_720,
        longitude_microdegrees: -135_278,
        altitude_centimetres: Some(3_520),
        satellites: Some(9),
        // 2026-12-01 10:45:12 UTC
        unix_seconds: 1_796_121_912,
    };
    const RMC_ONLY: GpsFix = GpsFix {
        altitude_centimetres: None,
        satellites: None,
        ..FIX
    };

    /// A sentence framed and checksummed as a receiver sends it.
    fn sentence(body: &str) -> String {
        let checksum = body.bytes().fold(0, |sum, byte| sum ^ byte);
        format!("${body}*{checksum:02X}\r\n")
    }

    fn fixes(parser: &mut NmeaParser, text: &str) -> Vec<GpsFix> {
        text.bytes().filter_map(|byte| parser.push(byte)).collect()
    }

    #[test]
    fn rmc_gives_a_fix_with_altitude_and_satellites_from_gga() {
        let mut parser = NmeaParser::new();
        let text = format!("{}{}{}", sentence(GGA), sentence(GSA), sentence(RMC));
        assert_eq!(fixes(&mut parser, &text), [FIX]);
        assert_eq!(parser.sentences(), 3);
    }

    #[test]
    fn checksums_are_checked() {
        let mut parser = NmeaParser::new();
        // The NMEA FAQ's example, with its published checksum
        let example = "$GPGGA,123519,4807.038,N,01131.000,E,1,08,0.9,545.4,M,46.9,M,,*47\r\n";
        assert!(fixes(&mut parser, example).is_empty());
        assert_eq!(parser.sentences(), 1);
        assert!(fixes(&mut parser, &example.replace("*47", "*48")).is_empty());
        assert!(fixes(&mut parser, &sentence(RMC).replace("5129", "5128")).is_empty());
        assert_eq!(parser.sentences(), 1);
    }

    #[test]
    fn gga_must_describe_the_same_moment() {
        let mut parser = NmeaParser::new();
        let stale = sentence(&GGA.replace("104512", "104500"));
        assert_eq!(
            fixes(&mut parser, &format!("{stale}{}", sentence(RMC))),
            [RMC_ONLY]
        );
        // The previous second's GGA is close enough, for receivers that send RMC first.
        let mut parser = NmeaParser::new();
        let previous = sentence(&GGA.replace("104512", "104511"));
        assert_eq!(
            fixes(&mut parser, &format!("{previous}{}", sentence(RMC))),
            [FIX]
        );
    }

    #[test]
    fn no_fix_from_an_unusable_rmc() {
        for rmc in [
            // The receiver has no fix.
            RMC.replace(",A,5129", ",V,5129"),
            RMC.replace(",A,V", ",N,V"),
            // A dead-reckoning estimate
            RMC.replace(",A,V", ",E,V"),
            // A GPS week rollover puts the date in 2006.
            RMC.replace("011226", "010106"),
            RMC.replace("011226", "310226"),
            RMC.replace("5129.6832", "5160.0000"),
            RMC.replace("5129.6832", "9100.0000"),
            RMC.replace(",N,", ",E,"),
            RMC.replace("104512.000", "1045"),
            String::from("GNRMC,104512.000,A,5129.6832,N"),
        ] {
            let mut parser = NmeaParser::new();
            assert!(fixes(&mut parser, &sentence(&rmc)).is_empty(), "{rmc}");
        }
    }

    #[test]
    fn hemispheres_set_the_sign() {
        let gga = "GPGGA,020304.00,3351.4920,S,15112.7890,E,1,12,0.8,-1.5,M,22.0,M,,";
        let rmc = "GPRMC,020304.00,A,3351.4920,S,15112.7890,E,0.0,0.0,290228,,,D";
        let mut parser = NmeaParser::new();
        let text = format!("{}{}", sentence(gga), sentence(rmc));
        assert_eq!(
            fixes(&mut parser, &text),
            [GpsFix {
                latitude_microdegrees: -33_858_200,
                longitude_microdegrees: 151_213_150,
                altitude_centimetres: Some(-150),
                satellites: Some(12),
                // 2028-02-29 02:03:04 UTC
                unix_seconds: 1_835_402_584,
            }]
        );
    }

    #[test]
    fn noise_and_overlong_lines_are_skipped() {
        let mut parser = NmeaParser::new();
        let mut text = String::from("\u{0}\u{ff}noise$GPTXT,01,01,02,ANTENNA OPEN*25\r\n$");
        text.push_str(&"1".repeat(500));
        // A sentence cut short by the next one
        text.push_str("\r\n$GNRMC,104512.000,A");
        text.push_str(&sentence(RMC));
        assert_eq!(fixes(&mut parser, &text), [RMC_ONLY]);
    }

    #[test]
    fn days_are_counted_from_1970() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        assert_eq!(days_from_civil(2026, 12, 1), 20_788);
        assert_eq!(days_from_civil(2028, 2, 29), 21_243);
    }
}
