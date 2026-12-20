use std::net::{IpAddr, ToSocketAddrs};

use anyhow::{bail, Context, Result};
use reqwest::Url;

/// Max length of a user-supplied URL (same limit the bot already uses).
pub const MAX_USER_URL_LEN: usize = 2048;

/// Memeriksa host lokal dan literal IP tanpa melakukan resolusi DNS.
pub fn is_forbidden_literal_host(host: &str) -> bool {
    let host = host
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(host);

    if host.eq_ignore_ascii_case("localhost") || host.eq_ignore_ascii_case("localhost.localdomain")
    {
        return true;
    }

    match host.parse::<IpAddr>() {
        Ok(ip) => is_forbidden_ip(ip),
        Err(_) => false,
    }
}

/// Memeriksa apakah alamat IP berada dalam rentang yang dilarang.
pub fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let octets = ip.octets();

            // Periksa reserved, CGNAT (RFC 6598 100.64.0.0/10), dan benchmarking secara langsung
            // agar tidak bergantung pada API pustaka standar yang belum stabil.
            // Rentang 240.0.0.0/4 juga mencakup alamat broadcast terbatas.
            let is_reserved = octets[0] >= 240;
            let is_cgnat = octets[0] == 100 && (octets[1] & 0b1100_0000) == 64;
            let is_benchmarking = octets[0] == 198 && (octets[1] == 18 || octets[1] == 19);
            // v70 audit: 0.0.0.0/8 (Linux memperlakukan 0.x sebagai lokal),
            // 192.0.0.0/24 (IETF special), TEST-NET dokumentasi.
            let is_this_network = octets[0] == 0;
            let is_ietf_special = octets[0] == 192 && octets[1] == 0 && octets[2] == 0;
            let is_test_net = (octets[0] == 192 && octets[1] == 0 && octets[2] == 2)
                || (octets[0] == 198 && octets[1] == 51 && octets[2] == 100)
                || (octets[0] == 203 && octets[1] == 0 && octets[2] == 113);

            is_this_network
                || is_ietf_special
                || is_test_net
                || ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || is_reserved
                || is_cgnat
                || is_benchmarking
                || ip.is_multicast()
        }
        IpAddr::V6(ip) => {
            let segments = ip.segments();

            // Rentang benchmarking IPv6 adalah 2001:2::/48.
            let is_benchmarking =
                segments[0] == 0x2001 && segments[1] == 0x0002 && segments[2] == 0;

            // Alamat IPv4 yang ditulis sebagai IPv6 tetap diperiksa agar
            // penulisan seperti ::ffff:127.0.0.1 tidak melewati pembatasan.
            let contains_forbidden_ipv4 = ip
                .to_ipv4()
                .map(|ipv4| is_forbidden_ip(IpAddr::V4(ipv4)))
                .unwrap_or(false);

            // v70 audit: dokumentasi 2001:db8::/32, discard-only 100::/64.
            let is_documentation = segments[0] == 0x2001 && segments[1] == 0x0db8;
            let is_discard =
                segments[0] == 0x0100 && segments[1] == 0 && segments[2] == 0 && segments[3] == 0;

            is_documentation
                || is_discard
                || ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || is_benchmarking
                || ip.is_multicast()
                || contains_forbidden_ipv4
        }
    }
}

/// Kebijakan redirect untuk semua HTTP client: maksimal 10 lompatan dan berhenti bila
/// tujuan redirect berupa host lokal / IP literal terlarang (mencegah pivot SSRF lewat 302).
/// Catatan: hanya memeriksa host literal (tanpa DNS) karena callback redirect bersifat sinkron.
pub fn redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("terlalu banyak redirect");
        }
        let blocked = attempt
            .url()
            .host_str()
            .is_some_and(is_forbidden_literal_host);
        if blocked {
            attempt.error("redirect ke alamat lokal diblokir")
        } else {
            attempt.follow()
        }
    })
}

/// Memvalidasi URL dan seluruh alamat hasil DNS sebelum mengembalikan URL normal.
pub async fn validate_public_url(raw: &str) -> Result<String> {
    let raw = raw.trim();

    if raw.is_empty() {
        bail!("Tautannya masih kosong. Silakan kirim URL yang valid.");
    }

    if raw.len() > MAX_USER_URL_LEN {
        bail!(
            "Tautan terlalu panjang. Batas panjang URL adalah {}. Silakan gunakan tautan yang lebih pendek.",
            MAX_USER_URL_LEN
        );
    }

    // Buang rincian kesalahan parser agar masukan pengguna tidak ikut tampil.
    let url = Url::parse(raw)
        .ok()
        .context("Tautan tidak valid. Silakan gunakan URL http atau https yang lengkap.")?;

    if !matches!(url.scheme(), "http" | "https") {
        bail!("Tautan harus menggunakan http atau https. Silakan periksa kembali tautannya.");
    }

    let host = url
        .host_str()
        .context("Tautan harus memiliki nama host yang valid.")?;

    if is_forbidden_literal_host(host) {
        bail!(
            "Tautan menuju alamat lokal atau jaringan terbatas tidak diizinkan. Silakan gunakan tautan publik."
        );
    }

    // host_str() menyertakan kurung pada IPv6, sedangkan resolusi dengan
    // pasangan (host, port) membutuhkan alamat IPv6 tanpa kurung.
    let host = host
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(host)
        .to_owned();
    let port = url.port_or_known_default().unwrap_or(443);

    // Resolusi dan pengumpulan seluruh alamat dilakukan di luar runtime async.
    let resolution = tokio::task::spawn_blocking(move || {
        (host.as_str(), port)
            .to_socket_addrs()
            .map(|addresses| addresses.map(|address| address.ip()).collect::<Vec<_>>())
    })
    .await;

    // Jangan teruskan rincian kesalahan DNS atau tugas ke pesan pengguna.
    let addresses = match resolution {
        Ok(Ok(addresses)) if !addresses.is_empty() => addresses,
        _ => {
            bail!("Maaf, host tidak dapat diverifikasi. Silakan periksa tautan dan coba lagi.");
        }
    };

    if addresses.into_iter().any(is_forbidden_ip) {
        bail!(
            "Tautan menuju alamat lokal atau jaringan terbatas tidak diizinkan. Silakan gunakan tautan publik."
        );
    }

    Ok(url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_forbidden_ips() {
        let addresses = [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.0.1",
            "169.254.169.254",
            "0.0.0.0",
            "::",
            "::1",
            "fc00::1",
            "fe80::1",
            "224.0.0.1",
            "ff02::1",
            "240.0.0.1",
            "255.255.255.255",
            "198.18.0.1",
            "198.19.255.255",
            "2001:2::1",
            "::ffff:127.0.0.1",
            "::ffff:10.1.2.3",
            "::ffff:169.254.169.254",
        ];

        for address in addresses {
            let ip = address
                .parse::<IpAddr>()
                .expect("Alamat IP uji harus valid");
            assert!(is_forbidden_ip(ip), "{address} seharusnya ditolak");
        }
    }

    #[test]
    fn permits_public_ips() {
        let addresses = [
            "8.8.8.8",
            "1.1.1.1",
            "93.184.216.34",
            "2606:4700:4700::1111",
            "172.32.0.1",
            "::ffff:8.8.8.8",
        ];

        for address in addresses {
            let ip = address
                .parse::<IpAddr>()
                .expect("Alamat IP uji harus valid");
            assert!(!is_forbidden_ip(ip), "{address} seharusnya diizinkan");
        }
    }

    #[test]
    fn rejects_forbidden_literal_hosts_without_dns() {
        let hosts = [
            "localhost",
            "LOCALHOST",
            "localhost.localdomain",
            "LOCALHOST.LOCALDOMAIN",
            "0.0.0.0",
            "127.0.0.1",
            "10.0.0.5",
            "192.168.1.1",
            "169.254.169.254",
            "::1",
            "::",
            "[::1]",
            "[::]",
            "[fc00::1]",
            "::ffff:127.0.0.1",
        ];

        for host in hosts {
            assert!(is_forbidden_literal_host(host), "{host} seharusnya ditolak");
        }
    }

    #[test]
    fn permits_normal_hostnames_and_public_literals_without_dns() {
        let hosts = [
            "example.com",
            "EXAMPLE.COM",
            "localhost.example.com",
            "8.8.8.8",
            "172.32.0.1",
            "2606:4700:4700::1111",
            "[2606:4700:4700::1111]",
        ];

        for host in hosts {
            assert!(
                !is_forbidden_literal_host(host),
                "{host} seharusnya diizinkan"
            );
        }
    }

    #[tokio::test]
    async fn rejects_empty_urls() {
        for raw in ["", " ", "\t\r\n"] {
            assert!(validate_public_url(raw).await.is_err());
        }
    }

    #[tokio::test]
    async fn rejects_too_long_urls() {
        let raw = format!("https://example.com/{}", "a".repeat(MAX_USER_URL_LEN));
        let error = validate_public_url(&raw)
            .await
            .expect_err("URL yang terlalu panjang harus ditolak");

        assert!(error.to_string().contains("terlalu panjang"));
    }

    #[tokio::test]
    async fn rejects_disallowed_schemes() {
        let urls = [
            "javascript:alert(1)",
            "data:text/plain,halo",
            "file:///contoh.txt",
        ];

        for raw in urls {
            assert!(validate_public_url(raw).await.is_err());
        }
    }

    #[tokio::test]
    async fn rejects_local_and_private_urls_without_dns() {
        let urls = [
            "http://localhost/x",
            "http://127.0.0.1/",
            "http://10.0.0.5/",
            "http://192.168.1.1/",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]/",
            "http://[::ffff:127.0.0.1]/",
            "  http://LOCALHOST/x  ",
        ];

        for raw in urls {
            assert!(validate_public_url(raw).await.is_err());
        }
    }

    #[tokio::test]
    async fn rejects_invalid_urls_without_echoing_input() {
        let raw = "bukan URL token-rahasia";
        let error = validate_public_url(raw)
            .await
            .expect_err("URL yang tidak valid harus ditolak");
        let message = error.to_string();

        assert!(!message.is_empty());
        assert!(!message.contains(raw));
        assert!(!message.contains("token-rahasia"));
    }

    #[test]
    fn rejects_cgnat_shared_space() {
        for addr in [
            "100.64.0.1",
            "100.100.100.200",
            "100.127.255.254",
            "::ffff:100.64.0.1",
        ] {
            let ip = addr.parse::<IpAddr>().unwrap();
            assert!(is_forbidden_ip(ip), "CGNAT {addr} seharusnya ditolak");
        }
        for ok in ["100.63.255.255", "100.128.0.1"] {
            let ip = ok.parse::<IpAddr>().unwrap();
            assert!(!is_forbidden_ip(ip), "IP publik {ok} seharusnya diizinkan");
        }
    }

    #[tokio::test]
    async fn public_url_handles_dns_success_or_failure_without_panicking() {
        match validate_public_url("https://example.com/").await {
            Ok(normalized) => assert_eq!(normalized, "https://example.com/"),
            Err(error) => assert!(!error.to_string().is_empty()),
        }
    }
}
