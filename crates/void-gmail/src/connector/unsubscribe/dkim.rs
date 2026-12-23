//! Who vouches for the `List-Unsubscribe` header.
//!
//! void does not verify signatures itself: it reads what Gmail found, in the
//! `Authentication-Results` header Gmail adds when a message arrives. The
//! sender can write such a header too, so only the one above everything the
//! sender wrote counts. What Gmail verified is then matched with the
//! `DKIM-Signature` header it is about, whose `h=` lists the signed headers.
//!
//! Anything missing, repeated or ambiguous is an error: the message is then
//! not trusted, and the user unsubscribes by hand.

use anyhow::{anyhow, bail};

use crate::api::MessageHeader;

/// The name Gmail gives itself in its results and in `Received`.
const GMAIL: &str = "mx.google.com";
/// Gmail shows the first characters of a signature to tell it from others.
const MIN_SIGNATURE_PREFIX: usize = 8;

/// A signature Gmail verified.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Signature {
    /// `d=`: the domain that signed.
    pub domain: String,
    /// `h=`, in lower case.
    headers: Vec<String>,
}

impl Signature {
    pub fn covers(&self, header: &str) -> bool {
        self.headers.iter().any(|h| h.eq_ignore_ascii_case(header))
    }
}

/// The signatures of a message that Gmail found valid; `headers` in the order
/// of the message.
pub(super) fn verified_signatures(headers: &[MessageHeader]) -> anyhow::Result<Vec<Signature>> {
    let signatures: Vec<_> = named(headers, "DKIM-Signature")
        .filter_map(|h| parse_signature(&h.value))
        .collect();
    let mut verified = Vec::new();
    for passed in passed(gmail_results(headers)?)? {
        let mut matching = signatures.iter().filter(|s| passed.is_about(s));
        // Two signatures that look the same: which one passed is unknown.
        if let (Some(signature), None) = (matching.next(), matching.next()) {
            verified.push(Signature {
                domain: signature.domain.clone(),
                headers: signature.headers.clone(),
            });
        }
    }
    Ok(verified)
}

fn named<'a>(
    headers: &'a [MessageHeader],
    name: &'a str,
) -> impl Iterator<Item = &'a MessageHeader> {
    headers
        .iter()
        .filter(move |h| h.name.eq_ignore_ascii_case(name))
}

/// The results of Gmail itself.
///
/// Every server writes on top of the headers it received. The first results
/// of the message must thus be right after the `Received` header of the server
/// that took it for Gmail, with only hops inside Google above.
fn gmail_results(headers: &[MessageHeader]) -> anyhow::Result<&str> {
    let missing = || anyhow!("Gmail did not say whether it is authentic");
    let at = headers
        .iter()
        .position(|h| h.name.eq_ignore_ascii_case("Authentication-Results"))
        .ok_or_else(missing)?;
    let mut hops = Vec::new();
    for hop in named(&headers[..at], "Received") {
        let hop = split_outside_quotes(&hop.value, ' ')?;
        hops.push(hop.into_iter().filter(|w| !w.is_empty()).collect());
    }
    let Some((entry, inside)) = hops.split_last() else {
        return Err(missing());
    };
    let entry: &Vec<String> = entry;
    let words: Vec<&str> = entry.iter().map(String::as_str).collect();
    if !matches!(words.as_slice(), ["from", _, "by", GMAIL, ..]) {
        return Err(missing());
    }
    let within_google = |hop: &Vec<String>| {
        hop.first().is_some_and(|w| w == "by")
            && hop
                .get(1)
                .is_some_and(|host| host.starts_with("2002:") || host.ends_with(".google.com"))
    };
    if !inside.iter().all(within_google) {
        return Err(missing());
    }
    Ok(&headers[at].value)
}

/// What Gmail says about a signature that passed.
struct Passed {
    /// `header.i`: the identity, `@domain` or `user@domain`.
    identity: String,
    selector: String,
    signature_prefix: String,
}

impl Passed {
    fn is_about(&self, signature: &ParsedSignature) -> bool {
        let domain = self
            .identity
            .rsplit_once('@')
            .map_or("", |(_, domain)| domain);
        let same_domain = domain == signature.domain
            || domain
                .strip_suffix(&signature.domain)
                .is_some_and(|sub| sub.ends_with('.'));
        same_domain
            && self.selector == signature.selector
            && signature.signature.starts_with(&self.signature_prefix)
    }
}

/// The `dkim=pass` results at the start of an `Authentication-Results` header
/// of Gmail. The other methods come after, and quote what the sender chose
/// (the envelope address): reading stops there.
fn passed(results: &str) -> anyhow::Result<Vec<Passed>> {
    let results = split_outside_quotes(results, ';')?;
    let mut results = results.iter().map(|r| r.trim());
    if results.next() != Some(GMAIL) {
        bail!("Gmail did not say whether it is authentic");
    }
    let mut passed = Vec::new();
    for result in results {
        let mut words = result.split_whitespace();
        let verdict = words.next().unwrap_or_default().to_ascii_lowercase();
        let Some(verdict) = verdict.strip_prefix("dkim=") else {
            break;
        };
        if verdict != "pass" {
            continue;
        }
        let properties: Vec<_> = words.filter_map(|w| w.split_once('=')).collect();
        let property = |name: &str| {
            let mut values = properties.iter().filter(|(n, _)| *n == name);
            match (values.next(), values.next()) {
                (Some((_, value)), None) => Some(value.to_string()),
                _ => None,
            }
        };
        let (Some(identity), Some(selector), Some(signature_prefix)) = (
            property("header.i"),
            property("header.s"),
            property("header.b"),
        ) else {
            continue;
        };
        if signature_prefix.len() >= MIN_SIGNATURE_PREFIX {
            passed.push(Passed {
                identity: identity.to_ascii_lowercase(),
                selector: selector.to_ascii_lowercase(),
                signature_prefix,
            });
        }
    }
    Ok(passed)
}

struct ParsedSignature {
    domain: String,
    selector: String,
    headers: Vec<String>,
    signature: String,
}

/// The tags of a `DKIM-Signature` header (RFC 6376); `None` when one is
/// missing or repeated.
fn parse_signature(value: &str) -> Option<ParsedSignature> {
    let mut tags = std::collections::HashMap::new();
    for tag in value.split(';').filter(|t| !t.trim().is_empty()) {
        let (name, value) = tag.split_once('=')?;
        let value: String = value.chars().filter(|c| !c.is_whitespace()).collect();
        if tags.insert(name.trim(), value).is_some() {
            return None;
        }
    }
    let headers = tags.remove("h")?.to_ascii_lowercase();
    Some(ParsedSignature {
        domain: tags
            .remove("d")
            .filter(|d| !d.is_empty())?
            .to_ascii_lowercase(),
        selector: tags.remove("s")?.to_ascii_lowercase(),
        headers: headers.split(':').map(String::from).collect(),
        signature: tags.remove("b")?,
    })
}

/// Cut `value` at each `separator` (a space stands for any white space)
/// outside quotes. Comments are left out, and the quotes removed.
fn split_outside_quotes(value: &str, separator: char) -> anyhow::Result<Vec<String>> {
    let mut parts = vec![String::new()];
    let mut quoted = false;
    let mut depth = 0;
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        let c = if c.is_whitespace() { ' ' } else { c };
        let part = parts.last_mut().expect("never empty");
        match c {
            '\\' if quoted || depth > 0 => {
                let escaped = chars.next();
                if depth == 0 {
                    part.extend(escaped);
                }
            }
            '"' if depth == 0 => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => {
                depth -= 1;
                if depth < 0 {
                    bail!("the results of Gmail are malformed");
                }
            }
            _ if depth > 0 => {}
            c if c == separator && !quoted => parts.push(String::new()),
            c => part.push(c),
        }
    }
    if quoted || depth > 0 {
        bail!("the results of Gmail are malformed");
    }
    Ok(parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOP: &str = "by 2002:a05:6402:1234:b0:5d with SMTP id x7csp1; Mon, 1 Jan 2026";
    const ENTRY: &str = "from mta.news.example (mta.news.example. [192.0.2.7])\r\n        \
                         by mx.google.com with ESMTPS id a1 for <me@example.com>";
    const RESULTS: &str = "mx.google.com;\r\n       dkim=pass header.i=@news.example \
                           header.s=s1 header.b=\"Ab/Cd+12\";\r\n       spf=pass (google.com: \
                           domain of b@news.example) smtp.mailfrom=b@news.example";
    const SIGNATURE: &str = "v=1; a=rsa-sha256; d=news.example; s=s1;\r\n h=From:Subject:\
                             List-Unsubscribe:\r\n  List-Unsubscribe-Post; bh=xyz=;\r\n \
                             b=Ab/C\r\n d+12345==";

    fn headers(list: &[(&str, &str)]) -> Vec<MessageHeader> {
        list.iter()
            .map(|(name, value)| MessageHeader {
                name: name.to_string(),
                value: value.to_string(),
            })
            .collect()
    }

    /// The headers of a message as Gmail delivers it, with `results`.
    fn delivered(results: &str, signatures: &[&str]) -> Vec<MessageHeader> {
        let mut list = vec![
            ("Delivered-To", "me@example.com"),
            ("Received", HOP),
            (
                "ARC-Authentication-Results",
                "i=1; mx.google.com; dkim=pass",
            ),
            ("Return-Path", "<b@news.example>"),
            ("Received", ENTRY),
            ("Received-SPF", "pass"),
            ("Authentication-Results", results),
        ];
        list.extend(signatures.iter().map(|s| ("DKIM-Signature", *s)));
        list.push(("From", "News <news@news.example>"));
        headers(&list)
    }

    fn domains(headers: &[MessageHeader]) -> Vec<String> {
        let found = verified_signatures(headers).unwrap_or_default();
        found.into_iter().map(|s| s.domain).collect()
    }

    #[test]
    fn a_signature_verified_by_gmail_is_found_with_what_it_covers() {
        let found = verified_signatures(&delivered(RESULTS, &[SIGNATURE])).unwrap();
        let [signature] = found.as_slice() else {
            panic!("{found:?}");
        };
        assert_eq!(signature.domain, "news.example");
        assert!(signature.covers("List-Unsubscribe"));
        assert!(signature.covers("List-Unsubscribe-Post"));
        assert!(!signature.covers("List-Id"));

        // A subdomain of the one that signed, unquoted, after a failed one.
        let results = "mx.google.com; dkim=fail header.i=@x.example header.s=s header.b=12345678; \
                       dkim=pass header.i=bounce@sub.news.example header.s=s1 header.b=Ab/Cd+12";
        assert_eq!(domains(&delivered(results, &[SIGNATURE])), ["news.example"]);
    }

    #[test]
    fn results_that_gmail_did_not_write_do_not_count() {
        // Gmail wrote none: the sender's is the first one.
        let forged = headers(&[
            ("Delivered-To", "me@example.com"),
            ("Received", HOP),
            ("Authentication-Results", RESULTS),
            ("DKIM-Signature", SIGNATURE),
        ]);
        assert!(verified_signatures(&forged).is_err());
        // Gmail's comes first and says otherwise.
        let mut both = delivered(
            "mx.google.com; dkim=fail header.i=@news.example",
            &[SIGNATURE],
        );
        both.extend(headers(&[("Authentication-Results", RESULTS)]));
        assert!(domains(&both).is_empty());
        // Another server took the message; the sender imitates Gmail below it.
        let mut imported = headers(&[("Received", "from evil.example by mail.example.org")]);
        imported.extend(delivered(RESULTS, &[SIGNATURE]));
        assert!(verified_signatures(&imported).is_err());
        // The name of the sending host is chosen by the sender.
        for entry in [
            "from x (by mx.google.com with) by mail.example.org",
            "from \"x by mx.google.com\" by mail.example.org",
            "from x by mx.google.com.evil.example with SMTP",
            "by mx.google.com with SMTP",
            "from x) by mx.google.com with SMTP",
        ] {
            let list = [
                ("Received", entry),
                ("Authentication-Results", RESULTS),
                ("DKIM-Signature", SIGNATURE),
            ];
            assert!(verified_signatures(&headers(&list)).is_err(), "{entry}");
        }
        assert!(verified_signatures(&headers(&[("DKIM-Signature", SIGNATURE)])).is_err());
    }

    #[test]
    fn a_result_must_name_one_signature_without_doubt() {
        for results in [
            "mail.example.org; dkim=pass header.i=@news.example header.s=s1 header.b=Ab/Cd+12",
            "mx.google.com; dkim=neutral header.i=@news.example header.s=s1 header.b=Ab/Cd+12",
            "mx.google.com; dkim=pass header.i=@evil.example header.s=s1 header.b=Ab/Cd+12",
            "mx.google.com; dkim=pass header.i=@evilnews.example header.s=s1 header.b=Ab/Cd+12",
            "mx.google.com; dkim=pass header.i=@news.example header.s=s2 header.b=Ab/Cd+12",
            "mx.google.com; dkim=pass header.i=@news.example header.s=s1 header.b=Zz/Cd+12",
            "mx.google.com; dkim=pass header.i=@news.example header.s=s1 header.b=Ab",
            "mx.google.com; dkim=pass header.i=@news.example header.s=s1",
            "mx.google.com; dkim=pass",
            // Quoted by Gmail, written by the sender.
            "mx.google.com; spf=pass smtp.mailfrom=\"x; dkim=pass header.i=@news.example \
             header.s=s1 header.b=Ab/Cd+12\"@evil.example",
            "mx.google.com; spf=pass smtp.mailfrom=x; dkim=pass header.i=@news.example \
             header.s=s1 header.b=Ab/Cd+12",
            "mx.google.com; (dkim=pass header.i=@news.example header.s=s1 header.b=Ab/Cd+12",
        ] {
            let found = domains(&delivered(results, &[SIGNATURE]));
            assert!(found.is_empty(), "{results}: {found:?}");
        }
        // A copy of the valid signature that claims to cover more.
        let copy = SIGNATURE.replace("From:", "From:List-Id:");
        assert!(domains(&delivered(RESULTS, &[SIGNATURE, &copy])).is_empty());
        assert!(domains(&delivered(RESULTS, &[&format!("{SIGNATURE}; h=From")])).is_empty());
        assert!(domains(&delivered(RESULTS, &["d=news.example; s=s1"])).is_empty());
    }
}
