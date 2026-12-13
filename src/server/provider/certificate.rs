//! Reads the expiry of a certificate, for the log and the expiry gauge.

use std::{net::SocketAddr, time::SystemTime};

/// Warn when a certificate has less than this left.
const WARN_BEFORE: u64 = 14 * 24 * 3600;

/// Reads one DER element: its tag, its content and what follows it.
fn element(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = input.split_first()?;
    let (&first, rest) = rest.split_first()?;

    let (length, rest) = if first & 0x80 == 0 {
        (usize::from(first), rest)
    } else {
        let count = usize::from(first & 0x7f);
        if count == 0 || count > 4 {
            return None;
        }

        let (bytes, rest) = rest.split_at_checked(count)?;
        (
            bytes
                .iter()
                .fold(0, |it, &byte| (it << 8) | usize::from(byte)),
            rest,
        )
    };

    let (content, rest) = rest.split_at_checked(length)?;
    Some((tag, content, rest))
}

/// Days from 1970-01-01 to a civil date (proleptic Gregorian).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;

    era * 146097 + day_of_era - 719468
}

/// A UTCTime (`YYMMDDHHMMSSZ`, years 50 to 99 are 19xx) or GeneralizedTime (`YYYYMMDDHHMMSSZ`).
fn time(tag: u8, content: &[u8]) -> Option<u64> {
    let text = std::str::from_utf8(content).ok()?;
    let digits = text.strip_suffix('Z')?;

    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }

    let (year, rest) = match (tag, digits.len()) {
        (0x17, 12) => {
            let year: i64 = digits.get(..2)?.parse().ok()?;
            (
                if year >= 50 { 1900 + year } else { 2000 + year },
                digits.get(2..)?,
            )
        }
        (0x18, 14) => (digits.get(..4)?.parse().ok()?, digits.get(4..)?),
        _ => return None,
    };

    let field = |at: usize| -> Option<i64> { rest.get(at..at + 2)?.parse().ok() };
    let (month, day, hour, minute, second) =
        (field(0)?, field(2)?, field(4)?, field(6)?, field(8)?);

    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }

    let seconds = days_from_civil(year, month, day) * 86400 + hour * 3600 + minute * 60 + second;
    u64::try_from(seconds).ok()
}

/// The `notAfter` of a DER certificate as a unix time, or `None` if it cannot be read.
pub fn not_after(certificate: &[u8]) -> Option<u64> {
    let (0x30, certificate, _) = element(certificate)? else {
        return None;
    };
    let (0x30, tbs, _) = element(certificate)? else {
        return None;
    };

    // The version is optional; the serial number, the signature algorithm and the issuer follow.
    let (tag, _, mut rest) = element(tbs)?;
    if tag != 0xa0 {
        rest = tbs;
    }

    for _ in 0..3 {
        rest = element(rest)?.2;
    }

    let (0x30, validity, _) = element(rest)? else {
        return None;
    };
    let (_, _, after) = element(validity)?;
    let (tag, content, _) = element(after)?;

    time(tag, content)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |it| it.as_secs())
}

/// Logs the expiry of the certificate an interface serves, and exports it.
#[allow(unused_variables)]
pub fn report(interface: SocketAddr, certificate: Option<&[u8]>) {
    let Some(not_after) = certificate.and_then(not_after) else {
        log::warn!("tls certificate expiry unreadable: interface={interface}");

        return;
    };

    #[cfg(feature = "prometheus")]
    crate::prometheus::METRICS
        .tls_certificate_not_after
        .with_label_values(&[&interface.to_string()])
        .set(i64::try_from(not_after).unwrap_or(i64::MAX));

    let now = now();
    if not_after <= now {
        log::warn!("tls certificate has expired: interface={interface}, not-after={not_after}");
    } else if not_after - now < WARN_BEFORE {
        log::warn!(
            "tls certificate expires soon: interface={interface}, days left={}",
            (not_after - now) / 86400
        );
    } else {
        log::info!(
            "tls certificate: interface={interface}, days left={}",
            (not_after - now) / 86400
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use proptest::prelude::*;
    use rcgen::{CertificateParams, KeyPair, date_time_ymd};

    fn certificate(year: i32, month: u8, day: u8) -> Vec<u8> {
        let mut params = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
        params.not_after = date_time_ymd(year, month, day);

        params
            .self_signed(&KeyPair::generate().unwrap())
            .unwrap()
            .der()
            .to_vec()
    }

    // 2031 is a UTCTime in the certificate, 2055 a GeneralizedTime (RFC 5280 switches at 2050).
    #[test]
    fn reads_not_after_in_both_time_encodings() {
        for (year, month, day) in [(2031, 6, 15), (2049, 12, 31), (2050, 1, 1), (2055, 1, 2)] {
            let expected = date_time_ymd(year, month, day).unix_timestamp() as u64;

            assert_eq!(
                not_after(&certificate(year, month, day)),
                Some(expected),
                "{year}-{month}-{day}"
            );
        }
    }

    #[test]
    fn utc_time_years_pivot_at_50() {
        // 2049-12-31 23:59:59 and 1950-01-01 00:00:00.
        assert_eq!(time(0x17, b"491231235959Z"), Some(2524607999));
        assert_eq!(
            time(0x17, b"500101000000Z"),
            None,
            "before 1970 is not a unix time"
        );
        assert_eq!(time(0x18, b"20500101000000Z"), Some(2524608000));
    }

    #[test]
    fn refuses_malformed_times() {
        for (tag, text) in [
            (0x17, "2506152359Z"),
            (0x17, "250615235959"),
            (0x17, "251315235959Z"),
            (0x17, "250632235959Z"),
            (0x17, "2506152459590Z"),
            (0x17, "25061523595aZ"),
            (0x18, "2025061523595Z"),
            (0x04, "250615235959Z"),
        ] {
            assert_eq!(time(tag, text.as_bytes()), None, "{text}");
        }
    }

    #[test]
    fn refuses_what_is_not_a_certificate() {
        let good = certificate(2031, 6, 15);

        assert_eq!(not_after(&[]), None);
        assert_eq!(not_after(b"-----BEGIN CERTIFICATE-----"), None);

        // Every truncation is refused rather than read out of bounds.
        for end in 0..good.len() {
            assert_eq!(not_after(&good[..end]), None, "truncated to {end}");
        }
    }

    proptest! {
        #[test]
        fn never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..256)) {
            let _ = not_after(&bytes);
        }

        // Corrupting a real certificate anywhere must not panic either.
        #[test]
        fn never_panics_on_a_corrupted_certificate(at in 0usize..400, value in any::<u8>()) {
            let mut good = certificate(2031, 6, 15);
            if let Some(byte) = good.get_mut(at) {
                *byte = value;
            }

            let _ = not_after(&good);
        }
    }
}
