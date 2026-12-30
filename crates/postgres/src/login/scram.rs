//! SCRAM: both sides prove that they know the password, and nobody who listens can do anything with what they say. As described in
//! [RFC 5802](https://www.rfc-editor.org/rfc/rfc5802) and [RFC 7677](https://www.rfc-editor.org/rfc/rfc7677):
//!
//! ```text
//! client: n,,n=,r=<nonce>                            server: r=<nonce><more>,s=<salt>,i=4096
//! client: c=biws,r=<nonce><more>,p=<proof>           server: v=<its own proof>
//! ```

use crate::{Error, Result, Secret, error::broken};
use aws_lc_rs::{constant_time::verify_slices_are_equal, digest, hmac, pbkdf2, rand};
use base64::prelude::{BASE64_STANDARD, Engine};
use std::num::NonZeroU32;

/// With more rounds than this, a server could keep us busy for seconds. The usual number is 4096.
const MOST_ROUNDS: u32 = 10_000_000;

const KEY: usize = 32;

/// Whether the proof is only good for this encrypted connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Bound {
    /// We can't do it, or nothing is encrypted.
    No,
    /// We could, but the server says that it can't. If that's not true, somebody is in between, and the server notices it.
    Refused,
    /// To the certificate with this hash.
    To(Vec<u8>),
}

impl Bound {
    /// The start of the first message, which is a part of the proof later.
    fn header(&self) -> &'static str {
        match self {
            Bound::No => "n,,",
            Bound::Refused => "y,,",
            Bound::To(_) => "p=tls-server-end-point,,",
        }
    }
}

/// What the server wants to know, in its first message.
pub struct Challenge<'a> {
    all: &'a str,
    nonce: &'a str,
    pub salt: Vec<u8>,
    pub rounds: NonZeroU32,
}

/// A password together with the salt of a server. That takes a while to calculate, and is the same for all connections.
#[derive(Debug)]
pub struct Salted {
    salt: Vec<u8>,
    rounds: NonZeroU32,
    key: Secret,
}

impl Salted {
    pub fn new(password: &Secret, salt: Vec<u8>, rounds: NonZeroU32) -> Salted {
        let mut key = [0; KEY];
        pbkdf2::derive(pbkdf2::PBKDF2_HMAC_SHA256, rounds, &salt, &normalized(password.bytes()), &mut key);
        Salted { salt, rounds, key: Secret::new(key) }
    }

    pub fn is_for(&self, challenge: &Challenge) -> bool {
        self.salt == challenge.salt && self.rounds == challenge.rounds
    }
}

/// What's needed for the next message.
pub struct Scram {
    bound: Bound,
    nonce: String,
}

/// After the last message of the client. The server has to answer with this.
pub struct Expected(hmac::Tag);

impl Scram {
    pub fn new(bound: Bound) -> Scram {
        let mut random = [0; 18];
        rand::fill(&mut random).expect("the system has random numbers");
        Scram::with_nonce(bound, BASE64_STANDARD.encode(random))
    }

    fn with_nonce(bound: Bound, nonce: String) -> Scram {
        Scram { bound, nonce }
    }

    /// Without a name, because the server only looks at the one that it knows already.
    fn first_without_header(&self) -> String {
        format!("n=,r={}", self.nonce)
    }

    /// Whether the password is [bound](Bound::To) to the connection.
    pub fn is_bound(&self) -> bool {
        matches!(self.bound, Bound::To(_))
    }

    pub fn first(&self) -> String {
        self.bound.header().to_string() + &self.first_without_header()
    }

    /// Reads the first message of the server.
    pub fn challenge<'a>(&self, first_of_server: &'a [u8]) -> Result<Challenge<'a>> {
        let Ok(all) = str::from_utf8(first_of_server) else { return broken("its answer for SCRAM isn't text") };
        let mut parts = all.split(',');
        let mut part = |name: &str| parts.next().and_then(|part| part.strip_prefix(name)).map_or_else(|| broken("its answer for SCRAM has another form"), Ok);
        let (nonce, salt, rounds) = (part("r=")?, part("s=")?, part("i=")?);
        if !nonce.starts_with(&self.nonce) || nonce.len() == self.nonce.len() {
            return broken("its answer for SCRAM is for somebody else");
        }
        let (Ok(salt), Ok(rounds)) = (BASE64_STANDARD.decode(salt), rounds.parse::<NonZeroU32>()) else { return broken("its answer for SCRAM has another form") };
        if rounds.get() > MOST_ROUNDS {
            return Err(Error::Login(format!("the server wants {rounds} rounds for the password, which would take too long. We do up to {MOST_ROUNDS}")));
        }
        Ok(Challenge { all, nonce, salt, rounds })
    }

    /// The last message.
    pub fn last(&self, salted: &Salted, Challenge { all: first_of_server, nonce, .. }: &Challenge) -> (String, Expected) {
        let salted = hmac::Key::new(hmac::HMAC_SHA256, salted.key.bytes());
        let client_key = hmac::sign(&salted, b"Client Key");
        let stored_key = hmac::Key::new(hmac::HMAC_SHA256, digest::digest(&digest::SHA256, client_key.as_ref()).as_ref());
        let server_key = hmac::Key::new(hmac::HMAC_SHA256, hmac::sign(&salted, b"Server Key").as_ref());

        let hash: &[u8] = if let Bound::To(hash) = &self.bound { hash } else { &[] };
        let without_proof = format!("c={},r={nonce}", BASE64_STANDARD.encode([self.bound.header().as_bytes(), hash].concat()));
        let all = format!("{},{first_of_server},{without_proof}", self.first_without_header());
        let signature = hmac::sign(&stored_key, all.as_bytes());
        let proof: Vec<u8> = client_key.as_ref().iter().zip(signature.as_ref()).map(|(key, signature)| key ^ signature).collect();
        (format!("{without_proof},p={}", BASE64_STANDARD.encode(proof)), Expected(hmac::sign(&server_key, all.as_bytes())))
    }
}

impl Expected {
    /// Whether the server knows the password as well, given its last message.
    pub fn check(&self, last_of_server: &[u8]) -> Result<()> {
        let proof = last_of_server.strip_prefix(b"v=").and_then(|proof| BASE64_STANDARD.decode(proof.split(|byte| *byte == b',').next()?).ok());
        match proof {
            Some(proof) if verify_slices_are_equal(&proof, self.0.as_ref()).is_ok() => Ok(()),
            _ => Err(Error::Login("the server can't prove that it knows the password, so it could be somebody else".into())),
        }
    }
}

/// Characters that look the same can be written in several ways. The server does the same when somebody sets a password, and also takes it as it is if that's not possible.
fn normalized(password: &[u8]) -> Vec<u8> {
    match str::from_utf8(password).ok().and_then(|text| stringprep::saslprep(text).ok()) {
        Some(text) => text.as_bytes().to_vec(),
        None => password.to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn last(scram: &Scram, password: &[u8], first_of_server: &[u8]) -> Result<(String, Expected)> {
        let challenge = scram.challenge(first_of_server)?;
        let salted = Salted::new(&Secret::new(password), challenge.salt.clone(), challenge.rounds);
        assert!(salted.is_for(&challenge) && !format!("{salted:?}").contains(&format!("{:?}", salted.key.bytes())));
        Ok(scram.last(&salted, &challenge))
    }

    /// The example of RFC 7677, which has a name.
    #[test]
    fn known_exchange() {
        let nonce = "rOprNGfwEbeRWgbNEkqO";
        let first_of_server = format!("r={nonce}%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096");
        // Ours is without the name, so the proof is another one. It was calculated with Python's `hashlib` and `hmac`.
        let scram = Scram::with_nonce(Bound::No, nonce.into());
        assert_eq!(scram.first(), format!("n,,n=,r={nonce}"));
        let (last, expected) = last(&scram, b"pencil", first_of_server.as_bytes()).unwrap();
        assert_eq!(last, "c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,p=qvT2SWdEH5Q06albL+hjSYuUhCG7VndFyzIb7CK4n9k=");
        expected.check(b"v=3HO6Qt1M4MKJrmlKaoOqLAI0/0TV0HZe7J9H3MBtSOg=").unwrap();
        for wrong in ["v=3HO6Qt1M4MKJrmlKaoOqLAI0/0TV0HZe7J9H3MBtSOA=", "v=", "e=other-error", "", "v=c2VjcmV0"] {
            assert!(matches!(expected.check(wrong.as_bytes()), Err(Error::Login(_))), "{wrong}");
        }
    }

    #[test]
    fn wrong_answers() {
        let scram = Scram::with_nonce(Bound::Refused, "abc".into());
        assert_eq!(scram.first(), "y,,n=,r=abc");
        for answer in ["", "r=abc", "r=abcd,s=", "r=abc,s=AAAA,i=4096", "r=abd1,s=AAAA,i=4096", "r=abcd,s=AA!A,i=4096", "r=abcd,s=AAAA,i=0", "r=abcd,s=AAAA,i=-1", "r=abcd,s=AAAA,i=x", "m=x,r=abcd,s=AAAA,i=4096", "s=AAAA,r=abcd,i=4096"] {
            assert!(matches!(last(&scram, b"x", answer.as_bytes()), Err(Error::Broken(_))), "{answer}");
        }
        assert!(matches!(last(&scram, b"x", b"r=abcd,s=AAAA,i=4000000000"), Err(Error::Login(_))));
        assert!(matches!(last(&scram, b"x", b"r=abcd\xff,s=AAAA,i=1"), Err(Error::Broken(_))));
        assert!(last(&scram, b"x", b"r=abcd,s=AAAA,i=1,more=x").is_ok());
        // Two nonces are never the same.
        assert_ne!(Scram::new(Bound::No).first(), Scram::new(Bound::No).first());
    }

    #[test]
    fn passwords() {
        // The ones from RFC 4013, apart from the wrong ones, which stay as they are.
        for (password, expected) in [("I\u{ad}X", "IX"), ("user", "user"), ("\u{aa}", "a"), ("\u{2168}", "IX"), ("\u{7}", "\u{7}"), ("z\u{307}", "\u{17c}"), ("a\u{a0}b", "a b")] {
            assert_eq!(normalized(password.as_bytes()), expected.as_bytes(), "{password:?}");
        }
        assert_eq!(normalized(b"\xff\xfe"), b"\xff\xfe");
    }
}
