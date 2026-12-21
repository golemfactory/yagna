use lazy_static::lazy_static;
use regex::Regex;
use std::io::{Error as IoError, ErrorKind as IoErrorKind};
use std::iter::FromIterator;
use std::net::IpAddr;

use hickory_resolver::config::{ResolverConfig, ResolverOpts};
use hickory_resolver::lookup::Lookup;
use hickory_resolver::net::NetError;
use hickory_resolver::proto::rr::RData;
use hickory_resolver::{net::runtime::TokioRuntimeProvider, TokioResolver};
use url::Url;

const DEFAULT_LOOKUP_DOMAIN: &str = "dev.golem.network";

/// Resolve the first SRV target in the default Yagna domain.
pub async fn resolve_yagna_srv_record(prefix: &str) -> std::io::Result<String> {
    resolve_srv_record(&yagna_srv_name(prefix)).await
}

fn yagna_srv_name(prefix: &str) -> String {
    format!("{}.{}", prefix.trim_end_matches('.'), DEFAULT_LOOKUP_DOMAIN)
}

async fn lookup_srv(record: &str) -> Result<Lookup, NetError> {
    let resolver: TokioResolver = TokioResolver::builder_with_config(
        ResolverConfig::udp_and_tcp(&hickory_resolver::config::GOOGLE),
        TokioRuntimeProvider::default(),
    )
    .with_options(ResolverOpts::default())
    .build()?;
    resolver.srv_lookup(record).await
}

/// Return every SRV target for clients that select their own server from a pool.
/// Preserve DNS names for TLS. An absent service returns an empty list.
pub async fn resolve_yagna_srv_targets(prefix: &str) -> std::io::Result<Vec<(String, u16)>> {
    srv_targets(lookup_srv(&yagna_srv_name(prefix)).await)
}

fn srv_targets(result: Result<Lookup, NetError>) -> std::io::Result<Vec<(String, u16)>> {
    let lookup = match result {
        Ok(lookup) => lookup,
        Err(err) if err.is_no_records_found() => return Ok(Vec::new()),
        Err(err) => return Err(std::io::Error::other(err)),
    };
    Ok(lookup
        .answers()
        .iter()
        .filter_map(|record| match &record.data {
            RData::SRV(srv) if !srv.target.is_root() => Some((srv.target.to_ascii(), srv.port)),
            _ => None,
        })
        .collect())
}

/// Performs lookup of the Service Record (SRV) in the Domain Name System
/// If successful responds in the format of `hostname:port`
pub async fn resolve_srv_record(record: &str) -> std::io::Result<String> {
    let lookup = lookup_srv(record).await.map_err(std::io::Error::other)?;
    let srv = lookup
        .answers()
        .iter()
        .find_map(|record| match &record.data {
            RData::SRV(value) => Some(value),
            _ => None,
        })
        .ok_or_else(|| IoError::from(IoErrorKind::NotFound))?;
    let addr = format!(
        "{}:{}",
        srv.target.to_string().trim_end_matches('.'),
        srv.port
    );

    log::debug!("Resolved address: {}", addr);
    Ok(addr)
}

pub async fn resolve_href_record(record: &str) -> std::io::Result<Vec<String>> {
    eprintln!("record={record}");
    let opts = ResolverOpts::default();

    let resolver: TokioResolver = TokioResolver::builder_with_config(
        ResolverConfig::udp_and_tcp(&hickory_resolver::config::CLOUDFLARE),
        TokioRuntimeProvider::default(),
    )
    .with_options(opts)
    .build()
    .map_err(std::io::Error::other)?;
    let txt = resolver
        .txt_lookup(record)
        .await
        .map_err(std::io::Error::other)?;
    Ok(txt
        .answers()
        .iter()
        .filter_map(|record| match &record.data {
            hickory_resolver::proto::rr::RData::TXT(value) => Some(value.to_string()),
            _ => None,
        })
        .collect())
}

/// Replace domain name in URL with resolved IP address
/// Hack required on windows to bypass failing resolution on Windows 10
/// Not needed when https://github.com/actix/actix-web/issues/1047 is resolved
pub async fn resolve_dns_record(request_url: &str) -> anyhow::Result<String> {
    let request_host = Url::parse(request_url)?
        .host()
        .ok_or_else(|| anyhow::anyhow!("Invalid url: {}", request_url))?
        .to_string();

    let address = resolve_dns_record_host(&request_host).await?;
    Ok(request_url.replace(&request_host, &address))
}

pub async fn resolve_dns_record_host(host: &str) -> anyhow::Result<String> {
    let resolver = TokioResolver::builder_with_config(
        ResolverConfig::udp_and_tcp(&hickory_resolver::config::GOOGLE),
        TokioRuntimeProvider::default(),
    )
    .with_options(ResolverOpts::default())
    .build()?;

    let response = resolver.lookup_ip(host).await?;
    let address = response
        .iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("DNS resolution failed for host: {}", host))?
        .to_string();
    Ok(address)
}

/// Try resolving hostname with `resolve_dns_record` or `resolve_dns_record_host`.
/// Returns the original URL if it fails.
pub async fn try_resolve_dns_record(request_url_or_host: &str) -> String {
    lazy_static! {
        static ref SCHEME_RE: Regex = Regex::new("(?i)^[a-z0-9\\-\\.]+?:").unwrap();
    }
    let dns_record_result = if SCHEME_RE.is_match(request_url_or_host) {
        resolve_dns_record(request_url_or_host).await
    } else {
        resolve_dns_record_host(request_url_or_host).await
    };
    match dns_record_result {
        Ok(url) => url,
        Err(e) => {
            log::warn!(
                "Error resolving hostname: {} url={}",
                e,
                request_url_or_host
            );
            request_url_or_host.to_owned()
        }
    }
}

/// Resolve all known IP addresses of a given domain
pub async fn resolve_domain_name<T: FromIterator<IpAddr>>(domain: &str) -> anyhow::Result<T> {
    let resolver = TokioResolver::builder_with_config(
        ResolverConfig::udp_and_tcp(&hickory_resolver::config::GOOGLE),
        TokioRuntimeProvider::default(),
    )
    .with_options(ResolverOpts::default())
    .build()?;
    let response = resolver.lookup_ip(domain).await?;
    Ok(T::from_iter(response.iter()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hickory_resolver::net::NoRecords;
    use hickory_resolver::proto::op::{Query, ResponseCode};
    use hickory_resolver::proto::rr::{rdata::SRV, Name, Record};

    #[test]
    fn srv_pool_preserves_all_targets_and_ports() {
        let name = yagna_srv_name("_iroh_relay._tcp");
        assert_eq!(name, "_iroh_relay._tcp.dev.golem.network");
        let owner = Name::from_ascii(name).unwrap();
        let records = [
            ("iroh.dev.golem.network.", 443),
            ("iroh2.golem.network.", 8443),
        ]
        .map(|(host, port)| {
            let srv = SRV::new(10, 1, port, Name::from_ascii(host).unwrap());
            Record::from_rdata(owner.clone(), 60, RData::SRV(srv))
        });
        let lookup = Lookup::new_with_max_ttl(Query::default(), records);
        assert_eq!(
            srv_targets(Ok(lookup)).unwrap(),
            [
                ("iroh.dev.golem.network.".to_owned(), 443),
                ("iroh2.golem.network.".to_owned(), 8443),
            ]
        );
    }

    #[test]
    fn absent_srv_service_is_distinct_from_a_resolver_error() {
        for code in [ResponseCode::NXDomain, ResponseCode::NoError] {
            let missing = NoRecords::new(Query::default(), code);
            assert!(srv_targets(Err(missing.into())).unwrap().is_empty());
        }
        let unavailable = RData::SRV(SRV::new(0, 0, 0, Name::root()));
        let lookup = Lookup::from_rdata(Query::default(), unavailable);
        assert!(srv_targets(Ok(lookup)).unwrap().is_empty());
        assert!(srv_targets(Err(NetError::Busy)).is_err());
    }
}
