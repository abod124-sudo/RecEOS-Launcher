//! A network error as the player should see it. reqwest's own text stops at
//! "error sending request for url (...)", which reads the same for a refused
//! connection, a DNS failure, a firewall and a certificate Windows doesn't
//! trust. The real reason is further down the error's source chain.

use std::error::Error;

/// The error with every cause behind it, and a hint when the cause is one a
/// player can fix on their own PC.
pub fn describe(e: &reqwest::Error) -> String {
    let mut text = e.to_string();
    let mut causes: Vec<String> = Vec::new();
    let mut source = e.source();
    while let Some(s) = source {
        let line = s.to_string();
        if !line.is_empty() && !text.contains(&line) && !causes.iter().any(|c| c.contains(&line)) {
            causes.push(line);
        }
        source = s.source();
    }
    if !causes.is_empty() {
        text.push_str(": ");
        text.push_str(&causes.join(": "));
    }
    if let Some(hint) = hint(&text) {
        text.push_str(". ");
        text.push_str(hint);
    }
    text
}

/// Only the cause, for messages that already say what failed.
pub fn cause(e: &reqwest::Error) -> String {
    let full = describe(e);
    let top = e.to_string();
    full.strip_prefix(&top)
        .map(|rest| rest.trim_start_matches(": ").trim_start_matches(". ").to_string())
        .filter(|rest| !rest.is_empty())
        .unwrap_or(full)
}

fn hint(text: &str) -> Option<&'static str> {
    let t = text.to_ascii_lowercase();
    if t.contains("certificate") || t.contains("unknownissuer") || t.contains("invalid peer") {
        Some("Something on this PC is intercepting HTTPS (antivirus web scanning or a proxy); allow the launcher in it or turn that scanning off")
    } else if t.contains("invalidcontenttype") || t.contains("corrupt message") || t.contains("invalidmessage") {
        // rustls got bytes that aren't TLS at all: something on the way answered in plain text instead of the
        // server (a proxy, a VPN or "booster" app, a school/work filter, an ISP block page). 2026-12-16 report.
        Some("Something on your network answered instead of Rec EOS (a proxy, VPN or booster app, a school or work network filter, or your internet provider). Turn off any proxy or VPN, or try another network such as a phone hotspot")
    } else if t.contains("dns") || t.contains("no such host") || t.contains("failed to lookup") || t.contains("name or service not known") {
        Some("This PC couldn't look up the server's address; check your DNS, VPN or ad-blocker")
    } else if t.contains("refused") || t.contains("forbidden by its access permissions") || t.contains("os error 10013") {
        Some("A firewall or antivirus is blocking the launcher; allow it and try again")
    } else if t.contains("timed out") || t.contains("os error 10060") {
        Some("The connection timed out; a firewall, VPN or slow network may be in the way")
    } else if t.contains("reset") || t.contains("os error 10054") || t.contains("unexpected eof") {
        Some("The connection was cut off; a firewall, antivirus or VPN may be in the way")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hints_name_the_likely_fix() {
        assert!(hint("invalid peer certificate: UnknownIssuer").unwrap().contains("antivirus"));
        assert!(hint("dns error: failed to lookup address information").unwrap().contains("DNS"));
        assert!(hint("tcp connect error: No connection could be made because the target machine actively refused it. (os error 10061)").unwrap().contains("firewall"));
        // The 2026-12-16 report, word for word: a TLS handshake answered with something that isn't TLS.
        assert!(hint("error sending request for url (https://cdn.rec-eos.com/downloads/pc/RecEOS-Base-20220211): client error (Connect): received corrupt message of type InvalidContentType").unwrap().contains("proxy"));
        assert!(hint("something else").is_none());
    }

    /// Live: the rustls client trusts the chains rec-eos.com and the report
    /// relay serve (GTS Root R4 and ISRG Root X2). `cargo test -- --ignored`.
    #[tokio::test]
    #[ignore]
    async fn live_endpoints_handshake_with_rustls() {
        let client = reqwest::Client::new();
        for url in [
            "https://cdn.rec-eos.com/downloads/pc/RecEOS-Base-20220211",
            "https://api.rec-eos.com/",
            "https://receos-bug-relay.receos-api.workers.dev/report",
        ] {
            let r = client.head(url).send().await;
            assert!(r.is_ok(), "{url}: {}", r.err().map(|e| describe(&e)).unwrap_or_default());
        }
    }

    #[tokio::test]
    async fn a_failed_connection_says_why() {
        // Port 9 on localhost: nothing listens, so the connection is refused.
        let e = reqwest::Client::new().get("http://127.0.0.1:9/").send().await.unwrap_err();
        let text = describe(&e);
        assert!(text.starts_with("error sending request"), "{text}");
        assert!(text.len() > e.to_string().len(), "no cause added: {text}");
    }
}
