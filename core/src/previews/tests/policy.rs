//! Which links may ever be fetched and which resolved answers may be
//! contacted, decided without a resolver (docs/guidelines/release.md R9).

use std::net::{IpAddr, Ipv6Addr};

use super::super::policy::{all_public, eligible};
use super::{PUBLIC, target};
#[test]
fn only_plain_public_https_pages_are_eligible() {
    let page = target();
    assert_eq!(page.origin(), "https://news.flare-fixture.net");
    assert_eq!(page.url(), "https://news.flare-fixture.net/today");
    for fine in [
        "https://news.flare-fixture.net/",
        "https://xn--bcher-kva.example-shop.de/2026/12/tides",
        "https://blog.flare-fixture.net/posts/how-tides-work",
    ] {
        assert!(eligible(fine).is_ok(), "{fine}");
    }
    for refused in [
        "http://news.flare-fixture.net/today",
        "https://user:pw@news.flare-fixture.net/",
        "https://news.flare-fixture.net:8443/",
        "https://news.flare-fixture.net/today?ref=1",
        "https://news.flare-fixture.net/today#top",
        "https://93.184.215.14/",
        "https://[2606:2800:220:1::1]/",
        "https://localhost/",
        "https://printer.local/",
        "https://router.home.arpa/",
        "https://intranet/",
        "https://www.example.com/",
        "https://flareaf.com/i/abcdef",
        "https://eu1.flareaf.com/",
        "https://news.flare-fixture.net/i/abcdef",
        "https://news.flare-fixture.net/l/abcdef",
        "https://news.flare-fixture.net/reset-password",
        "https://news.flare-fixture.net/oauth/callback",
        "https://news.flare-fixture.net/share/team",
        "https://news.flare-fixture.net/d/3f2c9a7e1b4d4c0e9f8a7b6c5d4e3f21",
        "https://news.flare-fixture.net/d/aB3dE5gH7jK9mN1pQ",
        "https://news.flare-fixture.net/a%2Fb",
        "https://news.flare-fixture.net/a%2e%2e/b",
        "https://news.flare-fixture.net/a%00b",
        "https://news.flare-fixture.net/a;jsessionid=1",
    ] {
        assert!(eligible(refused).is_err(), "{refused}");
    }
}

#[test]
fn one_unroutable_answer_refuses_the_whole_set() {
    assert!(all_public(&[PUBLIC]));
    assert!(all_public(&[IpAddr::V6(Ipv6Addr::new(
        0x2606, 0x2800, 0x220, 1, 0, 0, 0, 1
    ))]));
    assert!(!all_public(&[]));
    for denied in [
        "10.0.0.1",
        "127.0.0.1",
        "169.254.1.1",
        "172.16.0.1",
        "192.168.1.1",
        "100.64.0.1",
        "0.0.0.0",
        "224.0.0.1",
        "255.255.255.255",
        "198.18.0.1",
        "::1",
        "::",
        "::ffff:93.184.215.14",
        "64:ff9b::5db8:d70e",
        "fe80::1",
        "fc00::1",
        "ff02::1",
        "2001:db8::1",
        "2002:5db8:d70e::1",
    ] {
        let ip: IpAddr = denied.parse().expect("an address");
        assert!(!all_public(&[PUBLIC, ip]), "{denied}");
    }
}
