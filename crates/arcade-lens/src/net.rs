//! HTTP downloads (the Download action).

use std::time::Duration;

/// A server that never answers fails the action instead of leaving it running. The body gets longer: 512 MB may
/// come over a slow line.
const CONNECT: Duration = Duration::from_secs(15);
const ANSWER: Duration = Duration::from_secs(30);
const BODY: Duration = Duration::from_secs(30 * 60);

/// rustls on Linux; the operating system's TLS and certificate store on
/// Windows and macOS.
pub fn agent() -> ureq::Agent {
    #[cfg(not(target_os = "linux"))]
    {
        use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
        let tls = TlsConfig::builder().provider(TlsProvider::NativeTls).root_certs(RootCerts::PlatformVerifier).build();
        return timeouts(ureq::Agent::config_builder()).tls_config(tls).build().new_agent();
    }
    #[allow(unreachable_code)]
    timeouts(ureq::Agent::config_builder()).build().new_agent()
}

fn timeouts(c: ureq::config::ConfigBuilder<ureq::typestate::AgentScope>) -> ureq::config::ConfigBuilder<ureq::typestate::AgentScope> {
    c.timeout_connect(Some(CONNECT)).timeout_recv_response(Some(ANSWER)).timeout_recv_body(Some(BODY))
}

pub fn get_bytes(url: &str, limit: u64) -> Result<Vec<u8>, String> {
    let mut resp = agent().get(url).call().map_err(|e| e.to_string())?;
    resp.body_mut().with_config().limit(limit).read_to_vec().map_err(|e| e.to_string())
}
