//! Where messages may go. The address comes from the caller, who could make the
//! server ask for what only it can reach.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use http::Uri;

use super::WebhookConfig;
use crate::engine::{BoxFuture, Error};

/// Finds the addresses behind the name of a host.
pub type Resolve = Arc<dyn Fn(String) -> BoxFuture<Result<Vec<IpAddr>, Error>> + Send + Sync>;

impl WebhookConfig {
    /// Refuses a target that is not on the public internet. The name may lead
    /// elsewhere by the time the message is sent.
    pub(super) async fn check_target(&self, url: &str) -> Result<(), Error> {
        let uri = url.parse::<Uri>().ok().filter(|uri| uri.authority().is_some_and(|a| !a.as_str().contains('@')));
        let scheme = uri.as_ref().and_then(Uri::scheme_str);
        let is_http = self.any_target && scheme == Some("http");
        let (Some(host), true) = (uri.as_ref().and_then(Uri::host), is_http || scheme == Some("https")) else {
            let schemes = if self.any_target { "http or https" } else { "https" };
            return Err(Error::new(format!("`url` must be an {schemes} address")));
        };

        if self.any_target || self.addresses(host).await?.into_iter().all(is_public) {
            return Ok(());
        }

        Err(Error::new("`url` must lead to a public address"))
    }

    async fn addresses(&self, host: &str) -> Result<Vec<IpAddr>, Error> {
        if let Ok(address) = host.trim_start_matches('[').trim_end_matches(']').parse() {
            return Ok(vec![address]);
        }

        let resolve = self.resolve.as_ref();
        let resolve = resolve.ok_or_else(|| Error::new("this server can't look up the address of `url`"))?;
        let addresses = resolve(host.to_owned()).await?;
        if addresses.is_empty() {
            return Err(Error::new("the host of `url` was not found"));
        }

        Ok(addresses)
    }
}

/// Whether an address is on the public internet, by IANA's registries of special
/// addresses. The standard library's `is_global` is unstable, and the one of the
/// crate `ip_network` takes ways around it (NAT64, 6to4) for public.
fn is_public(address: IpAddr) -> bool {
    match address.to_canonical() {
        IpAddr::V4(address) => is_public_v4(address),
        IpAddr::V6(address) => is_public_v6(address),
    }
}

fn is_public_v4(address: Ipv4Addr) -> bool {
    let shared_or_special = match address.octets() {
        [0, ..] | [192, 0, 0, _] | [192, 88, 99, _] | [198, 18 | 19, ..] | [224..=255, ..] => true,
        [100, second, ..] => (64..128).contains(&second),
        _ => false,
    };

    !(shared_or_special
        || address.is_private()
        || address.is_loopback()
        || address.is_link_local()
        || address.is_documentation())
}

/// Public addresses are in `2000::/3`; a NAT64 leads to one of IPv4.
fn is_public_v6(address: Ipv6Addr) -> bool {
    match address.segments() {
        [0x64, 0xff9b, 0, 0, 0, 0, high, low] => {
            is_public_v4(Ipv4Addr::from_bits(u32::from(high) << 16 | u32::from(low)))
        }
        // protocol assignments such as Teredo, documentation, 6to4
        [0x2001, ..0x200 | 0xdb8, ..] | [0x2002, ..] | [0x3fff, ..0x1000, ..] => false,
        [first, ..] => first & 0xe000 == 0x2000,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_addresses_of_the_internet_are_public() {
        for address in ["1.1.1.1", "100.128.0.1", "172.32.0.1", "2606:4700::1111", "64:ff9b::1.1.1.1", "::ffff:1.1.1.1"]
        {
            assert!(is_public(address.parse().unwrap()), "{address}");
        }

        for address in [
            "0.0.0.0",
            "10.0.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "192.0.0.1",
            "192.168.1.1",
            "198.19.0.1",
            "203.0.113.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:10.0.0.1",
            "::127.0.0.1",
            "64:ff9b::10.0.0.1",
            "2001::1",
            "2001:db8::1",
            "2002:a00:1::",
            "fc00::1",
            "fd00:ec2::254",
            "fe80::1",
            "ff02::1",
        ] {
            assert!(!is_public(address.parse().unwrap()), "{address}");
        }
    }
}
