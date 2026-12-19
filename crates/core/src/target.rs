//! Transport-independent addresses used by configuration, discovery and launchers.
use crate::proto::DEFAULT_PORT;
use data_encoding::{BASE32_NOPAD, HEXLOWER};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr};

#[derive(Clone, PartialEq, Eq)]
pub enum Target {
    Lan {
        host: String,
        port: u16,
    },
    P2p {
        endpoint_id: String,
        password: Option<String>,
    },
    ShortId(String),
}

fn endpoint_id(s: &str) -> Result<String, String> {
    let bytes = match s.len() {
        64 => HEXLOWER.decode(s.to_ascii_lowercase().as_bytes()),
        52 => BASE32_NOPAD.decode(s.to_ascii_uppercase().as_bytes()),
        _ => return Err("设备 ID 无效".into()),
    }
    .ok()
    .and_then(|v| <[u8; 32]>::try_from(v).ok())
    .ok_or("设备 ID 无效")?;
    ed25519_dalek::VerifyingKey::from_bytes(&bytes).map_err(|_| "设备 ID 无效")?;
    Ok(HEXLOWER.encode(&bytes))
}

impl Target {
    pub fn parse(input: &str, default_port: u16) -> Result<Self, String> {
        let s = input.trim();
        if let Some(id) = s.strip_prefix("p2p:") {
            return Ok(Self::P2p {
                endpoint_id: endpoint_id(id)?,
                password: None,
            });
        }
        if let Some(rest) = s.strip_prefix("uulan://p2p/") {
            let (id, query) = rest.split_once('?').unwrap_or((rest, ""));
            let password = form_urlencoded::parse(query.as_bytes())
                .find(|(key, _)| key == "pw")
                .map(|(_, value)| value.into_owned());
            return Ok(Self::P2p {
                endpoint_id: endpoint_id(id)?,
                password,
            });
        }
        if let Ok(id) = endpoint_id(s) {
            return Ok(Self::P2p {
                endpoint_id: id,
                password: None,
            });
        }
        let digits: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        if digits.len() == 9 && digits.bytes().all(|b| b.is_ascii_digit()) {
            let mut chars = s.chars().peekable();
            for i in 0..9 {
                if i == 3 || i == 6 {
                    chars.next_if(|c| c.is_whitespace());
                }
                if !chars.next().is_some_and(|c| c.is_ascii_digit()) {
                    return Err("短 ID 格式无效".into());
                }
            }
            return Ok(Self::ShortId(digits));
        }
        if let Ok(addr) = s.parse::<SocketAddr>() {
            return Ok(Self::Lan {
                host: addr.ip().to_string(),
                port: addr.port(),
            });
        }
        if let Ok(ip) = s.parse::<IpAddr>() {
            return Ok(Self::Lan {
                host: ip.to_string(),
                port: default_port,
            });
        }
        let (host, port) = match s.split_once(':') {
            Some((h, p)) => (h, p.parse::<u16>().map_err(|_| "地址无效")?),
            None => (s, default_port),
        };
        if host.is_empty()
            || !host
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '-' | '.' | '_'))
        {
            return Err("请输入 IP、主机名或设备 ID".into());
        }
        Ok(Self::Lan {
            host: host.into(),
            port,
        })
    }

    pub fn is_lan(input: &str) -> bool {
        matches!(Self::parse(input, DEFAULT_PORT), Ok(Self::Lan { .. }))
    }

    pub fn logical_address(&self) -> (String, u16) {
        match self {
            Self::Lan { host, port } => (host.clone(), *port),
            Self::P2p { endpoint_id, .. } => (format!("p2p:{endpoint_id}"), DEFAULT_PORT),
            Self::ShortId(id) => (id.clone(), DEFAULT_PORT),
        }
    }

    pub fn invitation(id: &str, password: Option<&str>) -> String {
        let mut uri = format!("uulan://p2p/{id}");
        if let Some(password) = password {
            uri.push('?');
            uri.push_str(
                &form_urlencoded::Serializer::new(String::new())
                    .append_pair("pw", password)
                    .finish(),
            );
        }
        uri
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConnPath {
    Direct(String),
    Relay(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum P2pState {
    #[default]
    Offline,
    Connecting,
    Online,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct P2pStatus {
    pub state: P2pState,
    pub endpoint_id: Option<String>,
    pub relay_url: Option<String>,
    pub remote_id: Option<String>,
    pub path: Option<ConnPath>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct P2pConfig {
    pub enabled: bool,
    pub secret_key: String,
    pub relay_urls: Vec<String>,
    pub id_server: String,
}

pub trait IdResolver: Send + Sync {
    fn resolve(&self, short_id: &str) -> Result<String, String>;
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn target_forms() {
        let id = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
        for s in [
            id.into(),
            format!("p2p:{id}"),
            BASE32_NOPAD.encode(&HEXLOWER.decode(id.as_bytes()).unwrap()),
        ] {
            assert!(
                matches!(Target::parse(&s, DEFAULT_PORT), Ok(Target::P2p { endpoint_id, password: None }) if endpoint_id == id)
            );
        }
        let uri = Target::invitation(id, Some("密&+ ?"));
        assert!(
            matches!(Target::parse(&uri, DEFAULT_PORT), Ok(Target::P2p {password:Some(p),..}) if p=="密&+ ?")
        );
        for s in ["123456789", "123 456789", "123456 789", "123 456 789"] {
            assert!(
                matches!(Target::parse(s, DEFAULT_PORT), Ok(Target::ShortId(id)) if id=="123456789")
            );
        }
        for s in ["p2p:invalid", "12 3456789", "host:bad"] {
            assert!(Target::parse(s, DEFAULT_PORT).is_err());
        }
        for (s, h, p) in [
            ("[::1]:123", "::1", 123),
            ("::1", "::1", DEFAULT_PORT),
            ("host:12", "host", 12),
        ] {
            assert!(
                matches!(Target::parse(s, DEFAULT_PORT),Ok(Target::Lan{host,port}) if host==h && port==p)
            );
        }
    }
}
