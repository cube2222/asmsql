//! The few things in a certificate that `rustls` doesn't tell. A certificate is a tree of values in [DER](https://www.rfc-editor.org/rfc/rfc5280#section-4.1), and each of them has one
//! byte for its kind, then its length, and then what's in it.

use aws_lc_rs::digest::{Algorithm, SHA224, SHA256, SHA384, SHA512, digest};

const BIT_STRING: u8 = 3;
const OBJECT: u8 = 6;
const SEQUENCE: u8 = 0x30;
const SET: u8 = 0x31;

/// Some values, one after the other.
#[derive(Clone, Copy)]
struct Values<'a>(&'a [u8]);

struct Value<'a> {
    kind: u8,
    content: &'a [u8],
    /// With its kind and its length.
    whole: &'a [u8],
}

impl<'a> Iterator for Values<'a> {
    type Item = Value<'a>;

    /// Ends early if something is broken.
    fn next(&mut self) -> Option<Value<'a>> {
        let (&[kind, first], rest) = self.0.split_first_chunk()?;
        let (len, rest) = match first {
            // Longer ones say how many bytes their length has.
            0x81..=0x84 => {
                let (bytes, rest) = rest.split_at_checked((first & 0x7f) as usize)?;
                (bytes.iter().fold(0, |len, byte| len << 8 | *byte as usize), rest)
            }
            0..=0x7f => (first as usize, rest),
            // Not allowed in DER.
            0x80 | 0x85.. => return None,
        };
        let (content, rest) = rest.split_at_checked(len)?;
        let whole = &self.0[..self.0.len() - rest.len()];
        self.0 = rest;
        Some(Value { kind, content, whole })
    }
}

impl<'a> Values<'a> {
    /// The next one, which has to be of this kind.
    fn expect(&mut self, kind: u8) -> Option<Value<'a>> {
        self.next().filter(|value| value.kind == kind)
    }
}

/// Points into it.
pub struct Certificate<'a> {
    all: &'a [u8],
    /// How the authority has signed it.
    algorithm: Values<'a>,
    /// Two of them.
    dates: Values<'a>,
    subject: Values<'a>,
    /// Its public key, as another tree.
    pub whole_key: &'a [u8],
    extensions: Values<'a>,
}

impl<'a> Certificate<'a> {
    pub fn new(all: &'a [u8]) -> Option<Certificate<'a>> {
        let mut parts = Values(Values(all).expect(SEQUENCE)?.content);
        let mut fields = Values(parts.expect(SEQUENCE)?.content);
        let algorithm = Values(parts.expect(SEQUENCE)?.content);
        // Version 1 doesn't say which one it is.
        if fields.0.first() == Some(&0xa0) {
            fields.next();
        }
        // The number, the algorithm again, and who has made it.
        fields.by_ref().take(3).for_each(drop);
        let dates = Values(fields.expect(SEQUENCE)?.content);
        let subject = Values(fields.expect(SEQUENCE)?.content);
        let whole_key = fields.expect(SEQUENCE)?.whole;
        let extensions = fields.find(|field| field.kind == 0xa3).and_then(|field| Values(field.content).expect(SEQUENCE));
        Some(Certificate { all, algorithm, dates, subject, whole_key, extensions: Values(extensions.map_or(&[], |extensions| extensions.content)) })
    }

    /// When it starts and ends, in seconds since 1970.
    pub fn dates(mut self) -> Option<[i64; 2]> {
        Some([seconds(self.dates.next()?)?, seconds(self.dates.next()?)?])
    }

    /// For which algorithm its key is, and the key itself.
    pub fn key(&self) -> Option<(&'a [u8], &'a [u8])> {
        let mut parts = Values(Values(self.whole_key).expect(SEQUENCE)?.content);
        // The first byte says how many bits at the end are left out, and there's none.
        Some((parts.expect(SEQUENCE)?.content, parts.expect(BIT_STRING)?.content.strip_prefix(&[0])?))
    }

    /// What a password is bound to, which both sides can calculate: the hash of the certificate, with the same algorithm as in its signature, or with SHA-256 for old ones. `None` if
    /// [that's not defined](https://www.rfc-editor.org/rfc/rfc5929#section-4.1), such as for Ed25519.
    pub fn hash(mut self) -> Option<Vec<u8>> {
        const RSA: [u8; 8] = [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 1, 1];
        const ELLIPTIC: [u8; 6] = [0x2a, 0x86, 0x48, 0xce, 0x3d, 4];
        const SHA_2: [u8; 8] = [0x60, 0x86, 0x48, 1, 0x65, 3, 4, 2];
        let algorithm: &Algorithm = match self.algorithm.expect(OBJECT)?.content {
            [start @ .., 10] if *start == RSA => {
                // The one with a hash of its own, which is SHA-1 if it doesn't say anything.
                let hash = self.algorithm.expect(SEQUENCE).and_then(|options| Values(options.content).expect(0xa0));
                match hash.and_then(|hash| Values(Values(hash.content).expect(SEQUENCE)?.content).expect(OBJECT)).map(|hash| hash.content) {
                    Some([start @ .., number]) if *start == SHA_2 => sha_2(*number)?,
                    _ => &SHA256,
                }
            }
            [start @ .., 4 | 5] if *start == RSA => &SHA256,
            [start @ .., number @ 11..=14] if *start == RSA => sha_2(number - 10)?,
            [start @ .., 1] if *start == ELLIPTIC => &SHA256,
            [start @ .., 3, number @ 1..=4] if *start == ELLIPTIC => sha_2(if *number == 1 { 4 } else { number - 1 })?,
            _ => return None,
        };
        Some(digest(algorithm, self.all).as_ref().to_vec())
    }

    /// Whether it's for this host. `rustls` only looks at the list of names, but as in `psql`, the older way is fine as well: a name in the subject, if there's no such list. For an IP address,
    /// it can also be in there as if it was a name.
    pub fn is_for(&self, host: &str, is_address: bool) -> bool {
        const NAMES: [u8; 3] = [0x55, 0x1d, 17];
        const COMMON_NAME: [u8; 3] = [0x55, 4, 3];
        const DNS: u8 = 0x82;
        const IP: u8 = 0x87;
        let list = self.extensions.filter_map(|extension| {
            let mut parts = Values(extension.content);
            let is_list = parts.expect(OBJECT)?.content == NAMES;
            // There can be a flag before it.
            parts.last().filter(|_| is_list).and_then(|list| Values(list.content).expect(SEQUENCE))
        });
        let names: Vec<Value> = list.flat_map(|list| Values(list.content)).collect();
        if is_address && names.iter().any(|name| name.kind == DNS && name.content == host.as_bytes()) {
            return true;
        }
        if names.iter().any(|name| name.kind == if is_address { IP } else { DNS }) {
            return false;
        }
        let mut parts = self.subject.filter(|set| set.kind == SET).flat_map(|set| Values(set.content)).map(|part| Values(part.content));
        let name = parts.find_map(|mut part| (part.expect(OBJECT)?.content == COMMON_NAME).then(|| part.next())?);
        name.and_then(|name| str::from_utf8(name.content).ok()).is_some_and(|name| if is_address { name == host } else { fits(name, host) })
    }
}

fn sha_2(number: u8) -> Option<&'static Algorithm> {
    match number {
        1 => Some(&SHA256),
        2 => Some(&SHA384),
        3 => Some(&SHA512),
        4 => Some(&SHA224),
        _ => None,
    }
}

/// Such as `261230205602Z`, or with four digits for the year. With two, they are from 1950 to 2049.
fn seconds(time: Value) -> Option<i64> {
    let digits = time.content.strip_suffix(b"Z")?;
    let year_digits = match (time.kind, digits.len()) {
        (0x17, 12) => 2,
        (0x18, 14) => 4,
        _ => return None,
    };
    let number = |digits: &[u8]| digits.iter().try_fold(0, |number, digit| digit.is_ascii_digit().then(|| 10 * number + (digit - b'0') as i64));
    let (year, rest) = digits.split_at(year_digits);
    let year = match number(year)? {
        year if year_digits == 4 => year,
        year @ 0..50 => 2000 + year,
        year => 1900 + year,
    };
    let [month, day, hour, minute, second] = [0, 2, 4, 6, 8].map(|at| number(&rest[at..at + 2]));
    let (month @ 1..=12, day @ 1..=31) = (month?, day?) else { return None };
    // Years start in March here, so that the day that's sometimes there comes last.
    let (year, month) = if month > 2 { (year, month - 3) } else { (year - 1, month + 9) };
    let days = 365 * year + year.div_euclid(4) - year.div_euclid(100) + year.div_euclid(400) + (153 * month + 2) / 5 + day - 719_469;
    Some(((days * 24 + hour?) * 60 + minute?) * 60 + second?)
}

/// `*.example.com` is for `db.example.com`, but neither for `example.com` nor for `a.db.example.com`.
fn fits(name: &str, host: &str) -> bool {
    let host = host.strip_suffix('.').unwrap_or(host);
    match name.strip_prefix("*.") {
        Some(rest) => !rest.is_empty() && host.split_once('.').is_some_and(|(first, others)| !first.is_empty() && others.eq_ignore_ascii_case(rest)),
        None => !name.is_empty() && name.eq_ignore_ascii_case(host),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::prelude::{BASE64_STANDARD, Engine};

    /// For `db.test` in the subject, and `a.test`, `*.b.test` and `10.0.0.1` in the list. Signed with RSA-PSS and SHA-384.
    const LIST: &str = "MIICWTCCAY6gAwIBAgIUTHpFEaB/M4HMR9/VlYvxoG/X7V4wQQYJKoZIhvcNAQEKMDSgDzANBglghkgBZQMEAgIFAKEcMBoGCSqGSIb3DQEBCDANBglghkgBZQMEAgIFAKIDAgEwMBIxEDAOBgNVBA \
        MMB2RiLnRlc3QwHhcNMjYxMjMwMjA1NjAyWhcNMjcwMTI5MjA1NjAyWjASMRAwDgYDVQQDDAdkYi50ZXN0MIGfMA0GCSqGSIb3DQEBAQUAA4GNADCBiQKBgQDmurhV5+WurftDmEjx+nNjXWGjfvDA \
        XMxKAHMHFrIjUPasFhv7hSCzDzrtoggMs/argTBmxmlZEVEwciG4KsPCprqNHvBleT1Ai9dVFxWKU8MD/iIFQRkRBajv3Cz6ZwIvYn/c5qumDsBApGMttxUjRjJnDtCWwfV+uB/vmxLLRQIDAQABo0 \
        QwQjAhBgNVHREEGjAYggZhLnRlc3SCCCouYi50ZXN0hwQKAAABMB0GA1UdDgQWBBQmYEDvjBZpDS8Lsb1dHlZgQZ5Y4jBBBgkqhkiG9w0BAQowNKAPMA0GCWCGSAFlAwQCAgUAoRwwGgYJKoZIhvcN \
        AQEIMA0GCWCGSAFlAwQCAgUAogMCATADgYEAhJ+qQXVBJyIFWTj/7DCvOcOsRiwugJAm/gJ0SbUND8Yb3siy78MJjEes5MWBicexYI/6OhlKQJpCsAjZh4NBJlFAByec4Xhb+9GCUc1mdq2UkWy8uF \
        Pl41ORaat4pfRlBmsfViRtXRhE7Nc9+sPbTrB85NmXTs9xVMOcqt/hxpg=";

    /// For `*.c.test`, without any list. Signed with ECDSA and SHA-512.
    const SUBJECT: &str = "MIIBZzCCAQ2gAwIBAgIUEgwvGRtv1dNpTIRQ43LLFb6gvuQwCgYIKoZIzj0EAwQwIjENMAsGA1UECgwEU2hvcDERMA8GA1UEAwwIKi5jLnRlc3QwHhcNMjYxMjMwMjA1NjAyWhcNMzYwMTAxMDAwMD \
        AwWjAiMQ0wCwYDVQQKDARTaG9wMREwDwYDVQQDDAgqLmMudGVzdDBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABE3QaRZyiXrdeq7hAyfS5zbjCtwElTh/HI4b2rpBf3Z2muDsW9/N330Pv2nLQvK3 \
        xMAGozEPSgLPGOF4lKkkQC6jITAfMB0GA1UdDgQWBBQGm/V9EfjwR4vskTceodSQH6pCozAKBggqhkjOPQQDBANIADBFAiAMbV7TkM3d0+Stwl/Jv9sKVwDOhv9Un2t0v6fufJ527QIhAP1ayEdu8C \
        aVTlFEog2IVwzDqanSeIJbzh8uhdPfpcSe";

    fn decoded(text: &str) -> Vec<u8> {
        BASE64_STANDARD.decode(text.replace(' ', "")).unwrap()
    }

    #[test]
    fn known_certificates() {
        let (list, subject) = (decoded(LIST), decoded(SUBJECT));
        let [list_hash, subject_hash] = [&list, &subject].map(|all| Certificate::new(all).unwrap().hash().unwrap());
        // From `sha384sum` and `sha512sum`.
        assert!(list_hash.starts_with(&[0xe0, 0x4c, 0x0d, 0xe7]) && list_hash.len() == 48);
        assert!(subject_hash.starts_with(&[0xb2, 0xe5, 0x58, 0x25]) && subject_hash.len() == 64);
        let [list_dates, subject_dates] = [&list, &subject].map(|all| Certificate::new(all).unwrap().dates().unwrap());
        // From `date -u -d '2026-12-30 20:56:02' +%s`, 30 days later, and 2036-01-01.
        assert_eq!((list_dates, subject_dates), ([1798664162, 1801256162], [1798664162, 2082758400]));
        // If there's a list, that's for `rustls`, and the subject doesn't count.
        for (all, host, is_address, expected) in [
            (&list, "db.test", false, false),
            (&list, "10.0.0.1", true, false),
            (&subject, "a.c.test", false, true),
            (&subject, "A.C.Test", false, true),
            (&subject, "a.c.test.", false, true),
            (&subject, "a.b.c.test", false, false),
            (&subject, "c.test", false, false),
            (&subject, ".c.test", false, false),
            (&subject, "Shop", false, false),
            (&subject, "10.0.0.1", true, false),
        ] {
            assert_eq!(Certificate::new(all).unwrap().is_for(host, is_address), expected, "{host}");
        }
    }

    #[test]
    fn dates() {
        let of = |kind, text: &str| seconds(Value { kind, content: text.as_bytes(), whole: &[] });
        for (text, expected) in [("19700101000000Z", 0), ("20000229235959Z", 951868799), ("20000301000000Z", 951868800), ("21000301000000Z", 4107542400), ("99991231235959Z", 253402300799), ("19500101000000Z", -631152000)] {
            assert_eq!(of(0x18, text), Some(expected), "{text}");
        }
        assert_eq!((of(0x17, "491231235959Z"), of(0x17, "500101000000Z")), (Some(2524607999), Some(-631152000)));
        for (kind, text) in [(0x17, "19700101000000Z"), (0x18, "700101000000Z"), (0x18, "19701301000000Z"), (0x18, "19700100000000Z"), (0x18, "1970010100000xZ"), (0x18, "19700101000000"), (0x18, ""), (2, "700101000000Z")] {
            assert_eq!(of(kind, text), None, "{text}");
        }
    }

    /// Nothing in there can be trusted, because it comes from a server before we know who that is.
    #[test]
    fn broken_certificates() {
        let mut state = 5;
        for number in 0..200_000 {
            let mut all = decoded(if number % 2 == 0 { LIST } else { SUBJECT });
            for _ in 0..1 + random::next(&mut state) % 3 {
                let at = random::next(&mut state) as usize % all.len();
                match random::next(&mut state) % 4 {
                    0 => all.truncate(at + 1),
                    1 => _ = all.insert(at, random::next(&mut state) as u8),
                    _ => all[at] = random::next(&mut state) as u8,
                }
            }
            if let Some(certificate) = Certificate::new(&all) {
                certificate.key();
                certificate.is_for("a.test", false);
                certificate.is_for("10.0.0.1", true);
                certificate.hash();
                Certificate::new(&all).and_then(Certificate::dates);
            }
        }
    }
}
