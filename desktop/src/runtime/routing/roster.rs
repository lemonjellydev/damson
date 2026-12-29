//! Signed relay directory. A revision identifies one immutable list.
//! Only a new authorization from the offline key can reset the prior mappings.
use super::RelayUrl;
use aws_lc_rs::signature::{ED25519, UnparsedPublicKey};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) const MAX_BYTES: usize = 32 * 1024;
const MAX_ACTIVE: usize = 64;
const CERTIFICATE: &str = "damson-relay-signer-v1 ";
const FORMAT: &str = "damson-relays-v1 ";

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct List {
    generation: u64,
    signer: [u8; 32],
    pub revision: u64,
    entries: BTreeMap<u8, Option<String>>,
}

pub(in crate::runtime) fn hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != 2 * N
        || !text
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    {
        return None;
    }
    let mut result = [0; N];
    for (out, pair) in result.iter_mut().zip(text.as_bytes().as_chunks::<2>().0) {
        *out = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(result)
}

fn host_allowed(host: &str) -> bool {
    let labels = host.split('.');
    host.len() <= 238
        && host.contains('.')
        && !host.ends_with(".iroh.link")
        && host != "iroh.link"
        && !host.ends_with(".localhost")
        && !host.ends_with(".local")
        && host
            .rsplit('.')
            .next()
            .is_some_and(|s| s.bytes().any(|b| b.is_ascii_lowercase()))
        && labels.into_iter().all(|l| {
            (1..=63).contains(&l.len())
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
        && format!("https://{host}/")
            .parse::<RelayUrl>()
            .is_ok_and(|url| {
                url.host_str()
                    .is_some_and(|name| name.trim_end_matches('.') == host)
            })
}

impl List {
    pub(crate) fn verify(bytes: &[u8], key: &[u8; 32]) -> Option<Self> {
        if bytes.len() > MAX_BYTES || !bytes.is_ascii() {
            return None;
        }
        // The offline key authorizes one signing key per generation. The
        // routine signature binds the list to that exact authorization.
        let (cert_sig, rest) = std::str::from_utf8(bytes).ok()?.split_once('\n')?;
        let (list_sig, signed) = rest.split_once('\n')?;
        let (certificate, body) = signed.split_at(signed.find('\n')? + 1);
        UnparsedPublicKey::new(&ED25519, key)
            .verify(certificate.as_bytes(), &hex::<64>(cert_sig)?)
            .ok()?;
        let (serial, public) = certificate
            .strip_suffix('\n')?
            .strip_prefix(CERTIFICATE)?
            .split_once(' ')?;
        let generation = serial.parse::<u64>().ok()?;
        let signer = hex::<32>(public)?;
        if generation == 0 || generation.to_string() != serial || signer == *key {
            return None;
        }
        UnparsedPublicKey::new(&ED25519, signer)
            .verify(signed.as_bytes(), &hex::<64>(list_sig)?)
            .ok()?;
        let mut lines = body.strip_suffix('\n')?.split('\n');
        let serial = lines.next()?.strip_prefix(FORMAT)?;
        let revision = serial.parse::<u64>().ok()?;
        if revision == 0 || revision.to_string() != serial {
            return None;
        }
        let mut entries = BTreeMap::new();
        let mut hosts = BTreeSet::new();
        let mut last = 0;
        for row in lines {
            let (id, host) = row.split_once(' ')?;
            let number = id.parse::<u8>().ok()?;
            if number <= last || number.to_string() != id {
                return None;
            }
            last = number;
            let name = match host {
                "-" => None,
                _ if host_allowed(host) && hosts.insert(host) && hosts.len() <= MAX_ACTIVE => {
                    Some(host.to_owned())
                }
                _ => return None,
            };
            entries.insert(number, name);
        }
        Some(Self {
            generation,
            signer,
            revision,
            entries,
        })
    }

    pub(crate) fn version(&self) -> (u64, u64) {
        (self.generation, self.revision)
    }

    pub(crate) fn follows(&self, old: &Self) -> bool {
        // A retired signer must not be able to reserve operator numbers
        // permanently or prevent recovery by issuing a maximum revision.
        if self.generation != old.generation {
            return self.generation > old.generation;
        }
        if self.signer != old.signer {
            return false;
        }
        if self.revision <= old.revision {
            return self == old;
        }
        old.entries.iter().all(|(id, prior)| {
            self.entries
                .get(id)
                .is_some_and(|new| new.is_none() || new == prior)
        })
    }

    pub(crate) fn operators(&self) -> Vec<(u8, RelayUrl)> {
        self.entries
            .iter()
            .filter_map(|(&id, name)| {
                let host = name.as_ref()?;
                Some((id, format!("https://{host}/").parse().ok()?))
            })
            .collect()
    }
}

#[cfg(test)]
pub(in crate::runtime) mod tests {
    use super::*;
    use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair};

    fn authorized(
        root: &Ed25519KeyPair,
        signer: &Ed25519KeyPair,
        generation: u64,
        body: &str,
    ) -> Vec<u8> {
        use crate::runtime::vault::hex;
        let certificate = format!(
            "{CERTIFICATE}{generation} {}\n",
            hex(signer.public_key().as_ref())
        );
        let cert_sig = hex(root.sign(certificate.as_bytes()).as_ref());
        let signed = format!("{certificate}{body}");
        let sig = hex(signer.sign(signed.as_bytes()).as_ref());
        format!("{cert_sig}\n{sig}\n{signed}").into_bytes()
    }

    pub(in crate::runtime) fn document(root: &Ed25519KeyPair, body: &str) -> Vec<u8> {
        static SIGNER: std::sync::OnceLock<Ed25519KeyPair> = std::sync::OnceLock::new();
        authorized(
            root,
            SIGNER.get_or_init(|| Ed25519KeyPair::generate().unwrap()),
            1,
            body,
        )
    }

    #[test]
    fn only_a_new_authorization_can_replace_the_routine_signer() {
        let root = Ed25519KeyPair::generate().unwrap();
        let first = Ed25519KeyPair::generate().unwrap();
        let second = Ed25519KeyPair::generate().unwrap();
        let key = root.public_key().as_ref().try_into().unwrap();
        let issued = |signer, generation, serial| {
            let body = format!("{FORMAT}{serial}\n8 west.example.org\n");
            List::verify(&authorized(&root, signer, generation, &body), key).unwrap()
        };
        let current = issued(&first, 1, 25);
        assert!(!issued(&second, 1, 26).follows(&current));
        let next = issued(&second, 2, 1);
        let retired = List::verify(
            &authorized(&root, &first, 1, &format!("{FORMAT}26\n8 -\n")),
            key,
        )
        .unwrap();
        assert!(!issued(&first, 1, 27).follows(&retired));
        assert!(
            next.follows(&retired),
            "a new signer generation can restore the reviewed list"
        );
        assert!(next.follows(&current));
        assert!(!issued(&first, 1, u64::MAX).follows(&next));
        let body = format!("{FORMAT}2\n");
        let mut substituted = authorized(&root, &first, 1, &body);
        let replacement = authorized(&root, &second, 2, &body);
        substituted[..129].copy_from_slice(&replacement[..129]);
        assert!(List::verify(&substituted, key).is_none());
        assert!(List::verify(&authorized(&root, &root, 2, &body), key).is_none());
        assert!(List::verify(&authorized(&first, &second, 2, &body), key).is_none());
    }

    #[test]
    fn signatures_cover_the_version_and_every_operator() {
        let signing = Ed25519KeyPair::generate().unwrap();
        let wrong = Ed25519KeyPair::generate().unwrap();
        let key = signing.public_key().as_ref().try_into().unwrap();
        let body = "damson-relays-v1 42\n7 west.example.org\n51 east.example.org\n";
        let mut signed = document(&signing, body);
        let list = List::verify(&signed, key).unwrap();
        assert_eq!(list.revision, 42);
        assert_eq!(
            list.operators().iter().map(|x| x.0).collect::<Vec<_>>(),
            [7, 51]
        );
        assert!(List::verify(&document(&wrong, body), key).is_none());
        for pos in [0, 130, signed.len() - 3] {
            signed[pos] ^= 1;
            assert!(List::verify(&signed, key).is_none());
            signed[pos] ^= 1;
        }
        assert!(List::verify(&signed[..signed.len() - 1], key).is_none());
        assert!(List::verify(&vec![0; MAX_BYTES + 1], key).is_none());
    }

    #[test]
    fn empty_and_retired_lists_do_not_authorize_reassignment() {
        let signing = Ed25519KeyPair::generate().unwrap();
        let key = signing.public_key().as_ref().try_into().unwrap();
        let list = |body: &str| {
            List::verify(&document(&signing, &format!("{FORMAT}{body}")), key).unwrap()
        };
        let empty = list("1\n");
        assert!(empty.operators().is_empty());
        let next = list("2\n6 west.example.org\n");
        assert!(next.follows(&empty));
        assert!(next.follows(&next));
        assert!(!empty.follows(&next));
        assert!(!list("2\n6 east.example.org\n").follows(&next));
        assert!(!list("3\n6 east.example.org\n").follows(&next));
        assert!(!list("3\n").follows(&next));
        let retired = list("3\n6 -\n");
        assert!(retired.follows(&next));
        assert!(retired.operators().is_empty());
        assert!(!list("4\n6 west.example.org\n").follows(&retired));
    }

    #[test]
    fn a_valid_signature_does_not_override_address_or_size_limits() {
        let signing = Ed25519KeyPair::generate().unwrap();
        let key = signing.public_key().as_ref().try_into().unwrap();
        for entry in [
            "0 west.example.org",
            "256 east.example.org",
            "1 127.0.0.1",
            "1 X.example.org",
            "1 private.local",
            "1 relay.iroh.link",
            "1 0x7f000001",
            "1 a.example.org:443",
            "1 a.example.org/path",
            "1 a.example.org\n1 b.example.org",
            "1 a.example.org\n2 a.example.org",
        ] {
            let input = document(&signing, &format!("{FORMAT}3\n{entry}\n"));
            assert!(List::verify(&input, key).is_none());
        }
        let rows: String = (1..=65)
            .map(|id| format!("{id} r{id}.example.org\n"))
            .collect();
        assert!(List::verify(&document(&signing, &format!("{FORMAT}5\n{rows}")), key).is_none());
    }
}
