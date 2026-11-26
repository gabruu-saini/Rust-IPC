use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use chrono::{DateTime, TimeZone, Utc};
use md5::{Digest as _, Md5};
use openipc_core::entities::CameraCredentials;
use openipc_core::onvif::{
    repair_mojibake, MediaProfile, OnvifCapabilities, OnvifDeviceInfo, OnvifEndpoint,
    OnvifProbeSignature, PtzCapabilities, PtzMoveState, PtzPreset, PtzRange, PtzStatus,
    PtzVelocity,
};
use openipc_core::traits::OnvifClient;
use openipc_core::{CoreError, CoreResult};
use rand::RngCore;
use reqwest::{Client, StatusCode};
use roxmltree::{Document, Node};
use sha1::Sha1;
use url::Url;

const SOAP12_NS: &str = "http://www.w3.org/2003/05/soap-envelope";
const SOAP11_NS: &str = "http://schemas.xmlsoap.org/soap/envelope/";
const TDS_NS: &str = "http://www.onvif.org/ver10/device/wsdl";
const TRT_NS: &str = "http://www.onvif.org/ver10/media/wsdl";
const TPTZ_NS: &str = "http://www.onvif.org/ver20/ptz/wsdl";
const TT_NS: &str = "http://www.onvif.org/ver10/schema";
const WSSE_NS: &str =
    "http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd";
const WSU_NS: &str =
    "http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd";
const PW_DIGEST_TYPE: &str =
    "http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-username-token-profile-1.0#PasswordDigest";
const BASE64_TYPE: &str =
    "http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-soap-message-security-1.0#Base64Binary";

/// Lightweight unauthenticated HTTP fingerprint probe for `/onvif/device_service`.
#[derive(Clone)]
pub struct OnvifHttpFingerprint {
    http: Client,
}

impl Default for OnvifHttpFingerprint {
    fn default() -> Self {
        Self::new()
    }
}

impl OnvifHttpFingerprint {
    pub fn new() -> Self {
        let http = Client::builder()
            .timeout(Duration::from_secs(3))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("reqwest client");
        Self { http }
    }

    pub async fn probe(&self, host: &str, port: u16) -> Option<Url> {
        let uri = Url::parse(&format!(
            "http://{host}:{port}{}",
            OnvifProbeSignature::DEVICE_SERVICE_PATH
        ))
        .ok()?;
        let resp = self
            .http
            .post(uri.clone())
            .header(
                reqwest::header::CONTENT_TYPE,
                OnvifProbeSignature::CONTENT_TYPE,
            )
            .body(OnvifProbeSignature::REQUEST_ENVELOPE)
            .send()
            .await
            .ok()?;

        let bytes = resp.bytes().await.ok()?;
        let bounded = &bytes[..bytes.len().min(32 * 1024)];
        let text = String::from_utf8_lossy(bounded);
        if OnvifProbeSignature::looks_like_onvif(&text) {
            Some(uri)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ServiceKind {
    Media,
    Ptz,
}

/// Pure-Rust SOAP 1.2 / 1.1 ONVIF client with WS-UsernameToken Digest, HTTP Basic/Digest,
/// camera clock-offset caching, and multi-candidate service URL validation.
#[derive(Clone)]
pub struct SoapOnvifClient {
    http: Client,
    time_shifts_ms: Arc<Mutex<HashMap<String, i64>>>,
    soap11_hosts: Arc<Mutex<HashSet<String>>>,
    service_cache: Arc<Mutex<HashMap<(String, ServiceKind), Url>>>,
}

impl Default for SoapOnvifClient {
    fn default() -> Self {
        Self::new()
    }
}

impl SoapOnvifClient {
    pub fn new() -> Self {
        let http = Client::builder()
            .timeout(Duration::from_secs(8))
            .pool_max_idle_per_host(0)
            .build()
            .expect("reqwest client");
        Self {
            http,
            time_shifts_ms: Arc::new(Mutex::new(HashMap::new())),
            soap11_hosts: Arc::new(Mutex::new(HashSet::new())),
            service_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn host_port_key(url: &Url) -> String {
        format!(
            "{}:{}",
            url.host_str().unwrap_or(""),
            url.port_or_known_default().unwrap_or(80)
        )
    }

    fn build_envelope(
        soap11: bool,
        creds: Option<&CameraCredentials>,
        shift_ms: i64,
        body_xml: &str,
    ) -> String {
        let ns = if soap11 { SOAP11_NS } else { SOAP12_NS };
        let header = if let Some(c) = creds.filter(|c| !c.username.is_empty()) {
            let mut nonce = [0u8; 16];
            rand::thread_rng().fill_bytes(&mut nonce);
            let nonce_b64 = base64::engine::general_purpose::STANDARD.encode(nonce);
            let created_dt = Utc::now() + chrono::Duration::milliseconds(shift_ms);
            let created = created_dt.format("%Y-%m-%dT%H:%M:%SZ").to_string();

            let mut sha = Sha1::new();
            sha.update(nonce);
            sha.update(created.as_bytes());
            sha.update(c.password.as_bytes());
            let digest_b64 = base64::engine::general_purpose::STANDARD.encode(sha.finalize());

            format!(
                "<s:Header><wsse:Security xmlns:wsse=\"{WSSE_NS}\" xmlns:wsu=\"{WSU_NS}\" s:mustUnderstand=\"1\">\
                 <wsse:UsernameToken>\
                 <wsse:Username>{}</wsse:Username>\
                 <wsse:Password Type=\"{PW_DIGEST_TYPE}\">{digest_b64}</wsse:Password>\
                 <wsse:Nonce EncodingType=\"{BASE64_TYPE}\">{nonce_b64}</wsse:Nonce>\
                 <wsu:Created>{created}</wsu:Created>\
                 </wsse:UsernameToken></wsse:Security></s:Header>",
                xml_escape(&c.username)
            )
        } else {
            String::new()
        };

        format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
             <s:Envelope xmlns:s=\"{ns}\">{header}<s:Body>{body_xml}</s:Body></s:Envelope>"
        )
    }

    async fn send_soap(
        &self,
        service: &Url,
        action: &str,
        body_xml: &str,
        creds: Option<&CameraCredentials>,
        shift_ms: i64,
        soap11: bool,
    ) -> CoreResult<String> {
        let envelope = Self::build_envelope(soap11, creds, shift_ms, body_xml);
        let mut req = self.http.post(service.clone()).body(envelope.clone());
        if soap11 {
            req = req
                .header(reqwest::header::CONTENT_TYPE, "text/xml; charset=utf-8")
                .header("SOAPAction", format!("\"{action}\""));
        } else {
            req = req.header(
                reqwest::header::CONTENT_TYPE,
                format!("application/soap+xml; charset=utf-8; action=\"{action}\""),
            );
        }

        if let Some(c) = creds.filter(|c| !c.username.is_empty()) {
            let token = base64::engine::general_purpose::STANDARD
                .encode(format!("{}:{}", c.username, c.password).as_bytes());
            req = req.header(reqwest::header::AUTHORIZATION, format!("Basic {token}"));
        }

        let resp = req.send().await.map_err(|e| {
            CoreError::Unreachable(format!("ONVIF request to {service} failed: {e}"))
        })?;

        if resp.status() == StatusCode::UNAUTHORIZED {
            if let (Some(www_auth), Some(c)) = (
                resp.headers()
                    .get(reqwest::header::WWW_AUTHENTICATE)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string),
                creds.filter(|c| !c.username.is_empty()),
            ) {
                if let Some(digest_header) =
                    build_http_digest_auth(&www_auth, "POST", service.path(), c)
                {
                    let mut retry_req = self.http.post(service.clone()).body(envelope);
                    if soap11 {
                        retry_req = retry_req
                            .header(reqwest::header::CONTENT_TYPE, "text/xml; charset=utf-8")
                            .header("SOAPAction", format!("\"{action}\""));
                    } else {
                        retry_req = retry_req.header(
                            reqwest::header::CONTENT_TYPE,
                            format!("application/soap+xml; charset=utf-8; action=\"{action}\""),
                        );
                    }
                    retry_req = retry_req.header(reqwest::header::AUTHORIZATION, digest_header);
                    let retry_resp = retry_req.send().await.map_err(|e| {
                        CoreError::Unreachable(format!("ONVIF Digest retry failed: {e}"))
                    })?;
                    if retry_resp.status() == StatusCode::UNAUTHORIZED {
                        return Err(CoreError::Unauthorized(
                            "ONVIF returned 401 Unauthorized".into(),
                        ));
                    }
                    return retry_resp
                        .text()
                        .await
                        .map_err(|e| CoreError::Protocol(format!("read ONVIF response: {e}")));
                }
            }
            return Err(CoreError::Unauthorized(
                "ONVIF returned 401 Unauthorized".into(),
            ));
        }

        resp.text()
            .await
            .map_err(|e| CoreError::Protocol(format!("read ONVIF response: {e}")))
    }

    async fn call_raw(
        &self,
        service: &Url,
        action: &str,
        body_xml: &str,
        creds: Option<&CameraCredentials>,
        shift_ms: i64,
        retryable: bool,
    ) -> CoreResult<String> {
        let host_key = Self::host_port_key(service);
        let prefer_soap11 = self
            .soap11_hosts
            .lock()
            .map(|s| s.contains(&host_key))
            .unwrap_or(false);

        let first = self
            .send_soap(service, action, body_xml, creds, shift_ms, prefer_soap11)
            .await;

        let xml = match first {
            Ok(text) if parse_soap_body_has_payload(&text) => return Ok(text),
            Ok(text) if !prefer_soap11 && retryable => {
                if let Ok(fallback) = self
                    .send_soap(service, action, body_xml, creds, shift_ms, true)
                    .await
                {
                    if parse_soap_body_has_payload(&fallback) {
                        if let Ok(mut set) = self.soap11_hosts.lock() {
                            set.insert(host_key);
                        }
                        return Ok(fallback);
                    }
                }
                text
            }
            Ok(text) => text,
            Err(err) if !prefer_soap11 && retryable => {
                if let Ok(fallback) = self
                    .send_soap(service, action, body_xml, creds, shift_ms, true)
                    .await
                {
                    if parse_soap_body_has_payload(&fallback) {
                        if let Ok(mut set) = self.soap11_hosts.lock() {
                            set.insert(host_key);
                        }
                        return Ok(fallback);
                    }
                }
                return Err(err);
            }
            Err(err) => return Err(err),
        };

        if let Some(fault) = extract_soap_fault(&xml) {
            return Err(CoreError::Protocol(format!("ONVIF SOAP fault: {fault}")));
        }
        Ok(xml)
    }

    async fn get_time_shift_ms(&self, device_service: &Url) -> i64 {
        let body = format!("<tds:GetSystemDateAndTime xmlns:tds=\"{TDS_NS}\"/>");
        let Ok(xml) = self
            .call_raw(
                device_service,
                &format!("{TDS_NS}/GetSystemDateAndTime"),
                &body,
                None,
                0,
                true,
            )
            .await
        else {
            return 0;
        };

        let Ok(doc) = Document::parse(&xml) else {
            return 0;
        };
        let Some(utc) = find_descendant(&doc.root(), "UTCDateTime") else {
            return 0;
        };
        let Some(date) = find_child(utc, "Date") else {
            return 0;
        };
        let Some(time) = find_child(utc, "Time") else {
            return 0;
        };
        let (Some(y), Some(m), Some(d), Some(hh), Some(mm), Some(ss)) = (
            child_int(date, "Year"),
            child_int(date, "Month"),
            child_int(date, "Day"),
            child_int(time, "Hour"),
            child_int(time, "Minute"),
            child_int(time, "Second"),
        ) else {
            return 0;
        };
        let Some(cam_dt) = Utc
            .with_ymd_and_hms(y, m as u32, d as u32, hh as u32, mm as u32, ss as u32)
            .single()
        else {
            return 0;
        };
        (cam_dt - Utc::now()).num_milliseconds()
    }

    async fn call_authed(
        &self,
        service: &Url,
        endpoint: &OnvifEndpoint,
        action: &str,
        body_xml: &str,
        retryable: bool,
    ) -> CoreResult<String> {
        let host = endpoint
            .device_service_uri
            .host_str()
            .unwrap_or("")
            .to_ascii_lowercase();
        let shift = {
            self.time_shifts_ms
                .lock()
                .ok()
                .and_then(|m| m.get(&host).copied())
        };
        let shift = match shift {
            Some(s) => s,
            None => {
                let s = self.get_time_shift_ms(&endpoint.device_service_uri).await;
                if let Ok(mut map) = self.time_shifts_ms.lock() {
                    map.insert(host.clone(), s);
                }
                s
            }
        };

        match self
            .call_raw(
                service,
                action,
                body_xml,
                endpoint.credentials.as_ref(),
                shift,
                retryable,
            )
            .await
        {
            Ok(xml) => Ok(xml),
            Err(CoreError::Protocol(_)) => {
                let fresh = self.get_time_shift_ms(&endpoint.device_service_uri).await;
                if let Ok(mut map) = self.time_shifts_ms.lock() {
                    map.insert(host, fresh);
                }
                self.call_raw(
                    service,
                    action,
                    body_xml,
                    endpoint.credentials.as_ref(),
                    fresh,
                    retryable,
                )
                .await
            }
            Err(err) => Err(err),
        }
    }

    async fn resolve_service(&self, endpoint: &OnvifEndpoint, kind: ServiceKind) -> Url {
        let key = (endpoint.device_service_uri.to_string(), kind);
        if let Ok(cache) = self.service_cache.lock() {
            if let Some(u) = cache.get(&key) {
                return u.clone();
            }
        }

        let caps = self.get_capabilities(endpoint).await.ok();
        let advertised = caps.as_ref().and_then(|c| match kind {
            ServiceKind::Media => c.media_service_uri.clone(),
            ServiceKind::Ptz => c.ptz_service_uri.clone(),
        });

        let mut candidates = Vec::new();
        if let Some(adv) = &advertised {
            candidates.push(adv.clone());
        }
        if !candidates.iter().any(|u| u == &endpoint.device_service_uri) {
            candidates.push(endpoint.device_service_uri.clone());
        }
        if let Ok(alt) = endpoint.device_service_uri.join(match kind {
            ServiceKind::Media => "/onvif/media_service",
            ServiceKind::Ptz => "/onvif/ptz_service",
        }) {
            if !candidates.iter().any(|u| u == &alt) {
                candidates.push(alt);
            }
        }

        for cand in &candidates {
            if self.answers_service(cand, endpoint, kind).await {
                if let Ok(mut cache) = self.service_cache.lock() {
                    cache.insert(key, cand.clone());
                }
                return cand.clone();
            }
        }

        advertised.unwrap_or_else(|| endpoint.device_service_uri.clone())
    }

    async fn answers_service(
        &self,
        service: &Url,
        endpoint: &OnvifEndpoint,
        kind: ServiceKind,
    ) -> bool {
        let (action, body, expected) = match kind {
            ServiceKind::Media => (
                format!("{TRT_NS}/GetProfiles"),
                format!("<trt:GetProfiles xmlns:trt=\"{TRT_NS}\"/>"),
                "GetProfilesResponse",
            ),
            ServiceKind::Ptz => (
                format!("{TPTZ_NS}/GetNodes"),
                format!("<tptz:GetNodes xmlns:tptz=\"{TPTZ_NS}\"/>"),
                "GetNodesResponse",
            ),
        };
        let host = endpoint
            .device_service_uri
            .host_str()
            .unwrap_or("")
            .to_ascii_lowercase();
        let shift = self
            .time_shifts_ms
            .lock()
            .ok()
            .and_then(|m| m.get(&host).copied())
            .unwrap_or(0);
        match self
            .call_raw(
                service,
                &action,
                &body,
                endpoint.credentials.as_ref(),
                shift,
                true,
            )
            .await
        {
            Ok(xml) => Document::parse(&xml)
                .ok()
                .and_then(|doc| find_descendant(&doc.root(), expected).map(|_| true))
                .unwrap_or(false),
            Err(_) => false,
        }
    }
}

#[async_trait]
impl OnvifClient for SoapOnvifClient {
    async fn get_capabilities(&self, endpoint: &OnvifEndpoint) -> CoreResult<OnvifCapabilities> {
        let body = format!(
            "<tds:GetCapabilities xmlns:tds=\"{TDS_NS}\"><tds:Category>All</tds:Category></tds:GetCapabilities>"
        );
        let xml = self
            .call_authed(
                &endpoint.device_service_uri,
                endpoint,
                &format!("{TDS_NS}/GetCapabilities"),
                &body,
                true,
            )
            .await?;
        let doc = Document::parse(&xml)
            .map_err(|e| CoreError::Protocol(format!("parse GetCapabilities xml: {e}")))?;
        let caps = find_descendant(&doc.root(), "Capabilities");
        let media = caps
            .and_then(|c| find_child(c, "Media"))
            .and_then(|m| child_text(m, "XAddr"))
            .and_then(|s| Url::parse(&s).ok());
        let ptz = caps
            .and_then(|c| find_child(c, "PTZ"))
            .and_then(|m| child_text(m, "XAddr"))
            .and_then(|s| Url::parse(&s).ok());
        Ok(OnvifCapabilities {
            media_service_uri: media,
            ptz_service_uri: ptz,
        })
    }

    async fn get_device_information(
        &self,
        endpoint: &OnvifEndpoint,
    ) -> CoreResult<OnvifDeviceInfo> {
        let body = format!("<tds:GetDeviceInformation xmlns:tds=\"{TDS_NS}\"/>");
        let xml = self
            .call_authed(
                &endpoint.device_service_uri,
                endpoint,
                &format!("{TDS_NS}/GetDeviceInformation"),
                &body,
                true,
            )
            .await?;
        let doc = Document::parse(&xml)
            .map_err(|e| CoreError::Protocol(format!("parse GetDeviceInformation xml: {e}")))?;
        let root = doc.root();
        Ok(OnvifDeviceInfo {
            manufacturer: find_descendant(&root, "Manufacturer").and_then(node_text),
            model: find_descendant(&root, "Model").and_then(node_text),
            firmware_version: find_descendant(&root, "FirmwareVersion").and_then(node_text),
            serial_number: find_descendant(&root, "SerialNumber").and_then(node_text),
        })
    }

    async fn get_profiles(&self, endpoint: &OnvifEndpoint) -> CoreResult<Vec<MediaProfile>> {
        let media = self.resolve_service(endpoint, ServiceKind::Media).await;
        let body = format!("<trt:GetProfiles xmlns:trt=\"{TRT_NS}\"/>");
        let xml = self
            .call_authed(
                &media,
                endpoint,
                &format!("{TRT_NS}/GetProfiles"),
                &body,
                true,
            )
            .await?;
        let doc = Document::parse(&xml)
            .map_err(|e| CoreError::Protocol(format!("parse GetProfiles xml: {e}")))?;

        let mut profiles = Vec::new();
        for node in doc
            .descendants()
            .filter(|n| n.tag_name().name() == "Profiles")
        {
            let token = node.attribute("token").unwrap_or("").to_string();
            if token.is_empty() {
                continue;
            }
            let name = child_text(node, "Name").unwrap_or_else(|| token.clone());
            let ptz_cfg = find_child(node, "PTZConfiguration")
                .and_then(|p| p.attribute("token"))
                .map(str::to_string);
            let has_audio_in = find_child(node, "AudioEncoderConfiguration").is_some();
            let has_audio_out = find_child(node, "Extension")
                .and_then(|ext| find_child(ext, "AudioOutputConfiguration"))
                .is_some();
            profiles.push(MediaProfile {
                token,
                name,
                ptz_configuration_token: ptz_cfg,
                has_audio_in,
                has_audio_out,
            });
        }
        Ok(profiles)
    }

    async fn get_stream_uri(
        &self,
        endpoint: &OnvifEndpoint,
        profile_token: &str,
    ) -> CoreResult<Url> {
        let media = self.resolve_service(endpoint, ServiceKind::Media).await;
        let body = format!(
            "<trt:GetStreamUri xmlns:trt=\"{TRT_NS}\" xmlns:tt=\"{TT_NS}\">\
             <trt:StreamSetup><tt:Stream>RTP-Unicast</tt:Stream>\
             <tt:Transport><tt:Protocol>RTSP</tt:Protocol></tt:Transport></trt:StreamSetup>\
             <trt:ProfileToken>{}</trt:ProfileToken></trt:GetStreamUri>",
            xml_escape(profile_token)
        );
        let xml = self
            .call_authed(
                &media,
                endpoint,
                &format!("{TRT_NS}/GetStreamUri"),
                &body,
                true,
            )
            .await?;
        let doc = Document::parse(&xml)
            .map_err(|e| CoreError::Protocol(format!("parse GetStreamUri xml: {e}")))?;
        let uri_str = find_descendant(&doc.root(), "Uri")
            .and_then(node_text)
            .ok_or_else(|| {
                CoreError::Protocol(format!("GetStreamUri returned no URI for {profile_token}"))
            })?;
        Url::parse(&uri_str)
            .map_err(|e| CoreError::Protocol(format!("invalid stream URI '{uri_str}': {e}")))
    }

    async fn get_ptz_capabilities(
        &self,
        endpoint: &OnvifEndpoint,
        profile_token: &str,
    ) -> CoreResult<PtzCapabilities> {
        let profiles = self.get_profiles(endpoint).await?;
        let cfg_token = profiles
            .into_iter()
            .find(|p| p.token == profile_token)
            .and_then(|p| p.ptz_configuration_token);
        let Some(cfg_token) = cfg_token else {
            return Ok(PtzCapabilities::default());
        };

        let ptz = self.resolve_service(endpoint, ServiceKind::Ptz).await;
        let body = format!(
            "<tptz:GetConfigurationOptions xmlns:tptz=\"{TPTZ_NS}\">\
             <tptz:ConfigurationToken>{}</tptz:ConfigurationToken></tptz:GetConfigurationOptions>",
            xml_escape(&cfg_token)
        );
        let Ok(xml) = self
            .call_authed(
                &ptz,
                endpoint,
                &format!("{TPTZ_NS}/GetConfigurationOptions"),
                &body,
                true,
            )
            .await
        else {
            return Ok(PtzCapabilities::default());
        };

        let Ok(doc) = Document::parse(&xml) else {
            return Ok(PtzCapabilities::default());
        };
        let Some(spaces) = find_descendant(&doc.root(), "Spaces") else {
            return Ok(PtzCapabilities::default());
        };

        let rel_pts: Vec<Node<'_, '_>> = spaces
            .descendants()
            .filter(|n| n.tag_name().name() == "RelativePanTiltTranslationSpace")
            .collect();
        let rel_pt = rel_pts
            .iter()
            .copied()
            .find(|n| is_fov_space(*n))
            .or_else(|| rel_pts.first().copied());
        let rel_zoom = find_descendant(&spaces, "RelativeZoomTranslationSpace");
        let abs_zoom = find_descendant(&spaces, "AbsoluteZoomPositionSpace");
        let cont_pt = find_descendant(&spaces, "ContinuousPanTiltVelocitySpace");
        let cont_zoom = find_descendant(&spaces, "ContinuousZoomVelocitySpace");

        Ok(PtzCapabilities {
            supports_continuous_pan_tilt: cont_pt.is_some(),
            supports_continuous_zoom: cont_zoom.is_some(),
            supports_relative_pan_tilt: rel_pt.is_some(),
            supports_relative_zoom: rel_zoom.is_some(),
            supports_absolute: abs_zoom.is_some(),
            supports_home: true,
            supports_set_home: true,
            supports_move_status: true,
            relative_is_field_of_view: rel_pt.map(is_fov_space).unwrap_or(false),
            relative_pan: range_of(rel_pt, "XRange"),
            relative_tilt: range_of(rel_pt, "YRange"),
            relative_zoom: range_of(rel_zoom, "XRange"),
            absolute_zoom: range_of(abs_zoom, "XRange"),
        })
    }

    async fn continuous_move(
        &self,
        endpoint: &OnvifEndpoint,
        profile_token: &str,
        velocity: PtzVelocity,
        timeout_ms: Option<u64>,
    ) -> CoreResult<()> {
        let ptz = self.resolve_service(endpoint, ServiceKind::Ptz).await;
        let v = velocity.clamped();
        let timeout_xml = timeout_ms
            .map(|ms| format!("<tptz:Timeout>PT{:.3}S</tptz:Timeout>", ms as f64 / 1000.0))
            .unwrap_or_default();
        let body = format!(
            "<tptz:ContinuousMove xmlns:tptz=\"{TPTZ_NS}\" xmlns:tt=\"{TT_NS}\">\
             <tptz:ProfileToken>{}</tptz:ProfileToken>\
             <tptz:Velocity><tt:PanTilt x=\"{:.4}\" y=\"{:.4}\"/><tt:Zoom x=\"{:.4}\"/></tptz:Velocity>\
             {timeout_xml}</tptz:ContinuousMove>",
            xml_escape(profile_token),
            v.pan_x,
            v.tilt_y,
            v.zoom
        );
        self.call_authed(
            &ptz,
            endpoint,
            &format!("{TPTZ_NS}/ContinuousMove"),
            &body,
            true,
        )
        .await?;
        Ok(())
    }

    async fn relative_move(
        &self,
        endpoint: &OnvifEndpoint,
        profile_token: &str,
        step: PtzVelocity,
        speed: f32,
    ) -> CoreResult<()> {
        let ptz = self.resolve_service(endpoint, ServiceKind::Ptz).await;
        let pan_tilt = if step.pan_x != 0.0 || step.tilt_y != 0.0 {
            format!(
                "<tt:PanTilt x=\"{:.4}\" y=\"{:.4}\"/>",
                step.pan_x, step.tilt_y
            )
        } else {
            String::new()
        };
        let zoom = if step.zoom != 0.0 {
            format!("<tt:Zoom x=\"{:.4}\"/>", step.zoom)
        } else {
            String::new()
        };
        if pan_tilt.is_empty() && zoom.is_empty() {
            return Ok(());
        }
        let speed_xml = if speed > 0.0 {
            format!(
                "<tptz:Speed>{}{}</tptz:Speed>",
                if pan_tilt.is_empty() {
                    String::new()
                } else {
                    format!("<tt:PanTilt x=\"{speed:.4}\" y=\"{speed:.4}\"/>")
                },
                if zoom.is_empty() {
                    String::new()
                } else {
                    format!("<tt:Zoom x=\"{speed:.4}\"/>")
                }
            )
        } else {
            String::new()
        };
        let body = format!(
            "<tptz:RelativeMove xmlns:tptz=\"{TPTZ_NS}\" xmlns:tt=\"{TT_NS}\">\
             <tptz:ProfileToken>{}</tptz:ProfileToken>\
             <tptz:Translation>{pan_tilt}{zoom}</tptz:Translation>{speed_xml}</tptz:RelativeMove>",
            xml_escape(profile_token)
        );
        self.call_authed(
            &ptz,
            endpoint,
            &format!("{TPTZ_NS}/RelativeMove"),
            &body,
            false,
        )
        .await?;
        Ok(())
    }

    async fn stop_ptz(&self, endpoint: &OnvifEndpoint, profile_token: &str) -> CoreResult<()> {
        let ptz = self.resolve_service(endpoint, ServiceKind::Ptz).await;
        let body = format!(
            "<tptz:Stop xmlns:tptz=\"{TPTZ_NS}\">\
             <tptz:ProfileToken>{}</tptz:ProfileToken>\
             <tptz:PanTilt>true</tptz:PanTilt><tptz:Zoom>true</tptz:Zoom></tptz:Stop>",
            xml_escape(profile_token)
        );
        self.call_authed(&ptz, endpoint, &format!("{TPTZ_NS}/Stop"), &body, true)
            .await?;
        Ok(())
    }

    async fn get_presets(
        &self,
        endpoint: &OnvifEndpoint,
        profile_token: &str,
    ) -> CoreResult<Vec<PtzPreset>> {
        let ptz = self.resolve_service(endpoint, ServiceKind::Ptz).await;
        let body = format!(
            "<tptz:GetPresets xmlns:tptz=\"{TPTZ_NS}\">\
             <tptz:ProfileToken>{}</tptz:ProfileToken></tptz:GetPresets>",
            xml_escape(profile_token)
        );
        let xml = self
            .call_authed(
                &ptz,
                endpoint,
                &format!("{TPTZ_NS}/GetPresets"),
                &body,
                true,
            )
            .await?;
        let doc = Document::parse(&xml)
            .map_err(|e| CoreError::Protocol(format!("parse GetPresets xml: {e}")))?;
        let mut presets = Vec::new();
        for node in doc
            .descendants()
            .filter(|n| n.tag_name().name() == "Preset")
        {
            let Some(token) = node.attribute("token").filter(|s| !s.is_empty()) else {
                continue;
            };
            let name = child_text(node, "Name")
                .map(|s| repair_mojibake(&s))
                .unwrap_or_else(|| token.to_string());
            presets.push(PtzPreset {
                token: token.to_string(),
                name,
            });
        }
        Ok(presets)
    }

    async fn goto_preset(
        &self,
        endpoint: &OnvifEndpoint,
        profile_token: &str,
        preset_token: &str,
    ) -> CoreResult<()> {
        let ptz = self.resolve_service(endpoint, ServiceKind::Ptz).await;
        let body = format!(
            "<tptz:GotoPreset xmlns:tptz=\"{TPTZ_NS}\">\
             <tptz:ProfileToken>{}</tptz:ProfileToken>\
             <tptz:PresetToken>{}</tptz:PresetToken></tptz:GotoPreset>",
            xml_escape(profile_token),
            xml_escape(preset_token)
        );
        self.call_authed(
            &ptz,
            endpoint,
            &format!("{TPTZ_NS}/GotoPreset"),
            &body,
            true,
        )
        .await?;
        Ok(())
    }

    async fn set_preset(
        &self,
        endpoint: &OnvifEndpoint,
        profile_token: &str,
        name: &str,
    ) -> CoreResult<String> {
        let ptz = self.resolve_service(endpoint, ServiceKind::Ptz).await;
        let body = format!(
            "<tptz:SetPreset xmlns:tptz=\"{TPTZ_NS}\">\
             <tptz:ProfileToken>{}</tptz:ProfileToken>\
             <tptz:PresetName>{}</tptz:PresetName></tptz:SetPreset>",
            xml_escape(profile_token),
            xml_escape(name)
        );
        let xml = self
            .call_authed(
                &ptz,
                endpoint,
                &format!("{TPTZ_NS}/SetPreset"),
                &body,
                false,
            )
            .await?;
        let doc = Document::parse(&xml)
            .map_err(|e| CoreError::Protocol(format!("parse SetPreset xml: {e}")))?;
        Ok(find_descendant(&doc.root(), "PresetToken")
            .and_then(node_text)
            .unwrap_or_default())
    }

    async fn remove_preset(
        &self,
        endpoint: &OnvifEndpoint,
        profile_token: &str,
        preset_token: &str,
    ) -> CoreResult<()> {
        let ptz = self.resolve_service(endpoint, ServiceKind::Ptz).await;
        let body = format!(
            "<tptz:RemovePreset xmlns:tptz=\"{TPTZ_NS}\">\
             <tptz:ProfileToken>{}</tptz:ProfileToken>\
             <tptz:PresetToken>{}</tptz:PresetToken></tptz:RemovePreset>",
            xml_escape(profile_token),
            xml_escape(preset_token)
        );
        self.call_authed(
            &ptz,
            endpoint,
            &format!("{TPTZ_NS}/RemovePreset"),
            &body,
            false,
        )
        .await?;
        Ok(())
    }

    async fn get_ptz_status(
        &self,
        endpoint: &OnvifEndpoint,
        profile_token: &str,
    ) -> CoreResult<PtzStatus> {
        let ptz = self.resolve_service(endpoint, ServiceKind::Ptz).await;
        let body = format!(
            "<tptz:GetStatus xmlns:tptz=\"{TPTZ_NS}\">\
             <tptz:ProfileToken>{}</tptz:ProfileToken></tptz:GetStatus>",
            xml_escape(profile_token)
        );
        let xml = self
            .call_authed(&ptz, endpoint, &format!("{TPTZ_NS}/GetStatus"), &body, true)
            .await?;
        let doc = Document::parse(&xml)
            .map_err(|e| CoreError::Protocol(format!("parse GetStatus xml: {e}")))?;
        let root = doc.root();
        let pos = find_descendant(&root, "Position");
        let pan_tilt = pos.and_then(|p| find_descendant(&p, "PanTilt"));
        let zoom = pos.and_then(|p| find_descendant(&p, "Zoom"));
        let move_status = find_descendant(&root, "MoveStatus");

        let utc_time = find_descendant(&root, "UtcTime")
            .and_then(node_text)
            .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
            .map(|d| d.with_timezone(&Utc));

        Ok(PtzStatus {
            pan: pan_tilt
                .and_then(|n| n.attribute("x"))
                .and_then(|s| s.parse().ok())
                .unwrap_or(0.0),
            tilt: pan_tilt
                .and_then(|n| n.attribute("y"))
                .and_then(|s| s.parse().ok())
                .unwrap_or(0.0),
            zoom: zoom
                .and_then(|n| n.attribute("x"))
                .and_then(|s| s.parse().ok())
                .unwrap_or(0.0),
            pan_tilt_state: move_state_of(move_status, "PanTilt"),
            zoom_state: move_state_of(move_status, "Zoom"),
            utc_time,
        })
    }

    async fn goto_home(
        &self,
        endpoint: &OnvifEndpoint,
        profile_token: &str,
        speed: f32,
    ) -> CoreResult<()> {
        let ptz = self.resolve_service(endpoint, ServiceKind::Ptz).await;
        let speed_xml = if speed > 0.0 {
            format!("<tptz:Speed><tt:PanTilt x=\"{speed:.4}\" y=\"{speed:.4}\"/></tptz:Speed>")
        } else {
            String::new()
        };
        let body = format!(
            "<tptz:GotoHomePosition xmlns:tptz=\"{TPTZ_NS}\" xmlns:tt=\"{TT_NS}\">\
             <tptz:ProfileToken>{}</tptz:ProfileToken>{speed_xml}</tptz:GotoHomePosition>",
            xml_escape(profile_token)
        );
        self.call_authed(
            &ptz,
            endpoint,
            &format!("{TPTZ_NS}/GotoHomePosition"),
            &body,
            true,
        )
        .await?;
        Ok(())
    }

    async fn set_home(&self, endpoint: &OnvifEndpoint, profile_token: &str) -> CoreResult<()> {
        let ptz = self.resolve_service(endpoint, ServiceKind::Ptz).await;
        let body = format!(
            "<tptz:SetHomePosition xmlns:tptz=\"{TPTZ_NS}\">\
             <tptz:ProfileToken>{}</tptz:ProfileToken></tptz:SetHomePosition>",
            xml_escape(profile_token)
        );
        self.call_authed(
            &ptz,
            endpoint,
            &format!("{TPTZ_NS}/SetHomePosition"),
            &body,
            true,
        )
        .await?;
        Ok(())
    }
}

fn xml_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn find_descendant<'a>(node: &Node<'a, 'a>, local_name: &str) -> Option<Node<'a, 'a>> {
    node.descendants()
        .find(|n| n.is_element() && n.tag_name().name() == local_name)
}

fn find_child<'a>(node: Node<'a, 'a>, local_name: &str) -> Option<Node<'a, 'a>> {
    node.children()
        .find(|n| n.is_element() && n.tag_name().name() == local_name)
}

fn node_text(node: Node<'_, '_>) -> Option<String> {
    node.text()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn child_text(node: Node<'_, '_>, local_name: &str) -> Option<String> {
    find_child(node, local_name).and_then(node_text)
}

fn child_int(node: Node<'_, '_>, local_name: &str) -> Option<i32> {
    child_text(node, local_name).and_then(|s| s.parse::<i32>().ok())
}

fn is_fov_space(node: Node<'_, '_>) -> bool {
    child_text(node, "URI")
        .map(|u| u.to_ascii_lowercase().contains("translationspacefov"))
        .unwrap_or(false)
}

fn range_of(space: Option<Node<'_, '_>>, axis: &str) -> PtzRange {
    let Some(s) = space else {
        return PtzRange::NORMALIZED;
    };
    let Some(range) = find_descendant(&s, axis) else {
        return PtzRange::NORMALIZED;
    };
    let min = child_text(range, "Min").and_then(|v| v.parse::<f32>().ok());
    let max = child_text(range, "Max").and_then(|v| v.parse::<f32>().ok());
    match (min, max) {
        (Some(min), Some(max)) => PtzRange { min, max },
        _ => PtzRange::NORMALIZED,
    }
}

fn move_state_of(move_status: Option<Node<'_, '_>>, axis: &str) -> PtzMoveState {
    match move_status
        .and_then(|n| child_text(n, axis))
        .map(|s| s.to_ascii_uppercase())
        .as_deref()
    {
        Some("IDLE") => PtzMoveState::Idle,
        Some("MOVING") => PtzMoveState::Moving,
        _ => PtzMoveState::Unknown,
    }
}

fn parse_soap_body_has_payload(xml: &str) -> bool {
    let Ok(doc) = Document::parse(xml) else {
        return false;
    };
    let Some(body) = find_descendant(&doc.root(), "Body") else {
        return false;
    };
    let Some(first) = body.children().find(|n| n.is_element()) else {
        return false;
    };
    first.tag_name().name() != "Fault"
}

fn extract_soap_fault(xml: &str) -> Option<String> {
    let doc = Document::parse(xml).ok()?;
    let fault = find_descendant(&doc.root(), "Fault")?;
    let reason = find_descendant(&fault, "Text")
        .or_else(|| find_descendant(&fault, "faultstring"))
        .and_then(node_text)
        .unwrap_or_else(|| "SOAP Fault".to_string());
    Some(reason)
}

pub fn build_http_digest_auth(
    www_authenticate: &str,
    method: &str,
    uri_path: &str,
    creds: &CameraCredentials,
) -> Option<String> {
    let trimmed = www_authenticate.trim();
    let rest = trimmed
        .strip_prefix("Digest ")
        .or_else(|| trimmed.strip_prefix("digest "))?;

    let mut params = HashMap::new();
    for part in rest.split(',') {
        if let Some((k, v)) = part.trim().split_once('=') {
            params.insert(
                k.trim().to_ascii_lowercase(),
                v.trim().trim_matches('"').to_string(),
            );
        }
    }

    let realm = params.get("realm")?;
    let nonce = params.get("nonce")?;
    let qop = params.get("qop").map(|q| q.as_str());
    let opaque = params.get("opaque");

    let ha1 = md5_hex(&format!("{}:{}:{}", creds.username, realm, creds.password));
    let ha2 = md5_hex(&format!("{method}:{uri_path}"));

    let cnonce = format!("{:08x}", rand::random::<u32>());
    let nc = "00000001";

    let response = if qop.map(|q| q.contains("auth")).unwrap_or(false) {
        md5_hex(&format!("{ha1}:{nonce}:{nc}:{cnonce}:auth:{ha2}"))
    } else {
        md5_hex(&format!("{ha1}:{nonce}:{ha2}"))
    };

    let mut header = format!(
        "Digest username=\"{}\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{uri_path}\", response=\"{response}\"",
        creds.username
    );
    if qop.map(|q| q.contains("auth")).unwrap_or(false) {
        header.push_str(&format!(", qop=auth, nc={nc}, cnonce=\"{cnonce}\""));
    }
    if let Some(op) = opaque {
        header.push_str(&format!(", opaque=\"{op}\""));
    }
    Some(header)
}

fn md5_hex(input: &str) -> String {
    let mut h = Md5::new();
    h.update(input.as_bytes());
    hex::encode(h.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn builds_ws_security_and_http_digest() {
        let creds = CameraCredentials::new("admin", "pass123");
        let env = SoapOnvifClient::build_envelope(false, Some(&creds), 0, "<tds:GetCapabilities/>");
        assert!(env.contains("wsse:Password"));
        assert!(env.contains("PasswordDigest"));

        let hdr = build_http_digest_auth(
            "Digest realm=\"IPCam\", nonce=\"abc123\", qop=\"auth\"",
            "POST",
            "/onvif/device_service",
            &creds,
        )
        .unwrap();
        assert!(hdr.starts_with("Digest username=\"admin\""));
        assert!(hdr.contains("qop=auth"));
    }

    #[tokio::test]
    async fn soap_client_parses_profiles_and_stream_uri() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let service_url = format!("http://{}/onvif/device_service", addr);

        let srv_url = service_url.clone();
        tokio::spawn(async move {
            for _ in 0..5 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let xml = if req.contains("GetSystemDateAndTime") {
                    r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Body><GetSystemDateAndTimeResponse><SystemDateAndTime><UTCDateTime><Time><Hour>12</Hour><Minute>0</Minute><Second>0</Second></Time><Date><Year>2026</Year><Month>11</Month><Day>26</Day></Date></UTCDateTime></SystemDateAndTime></GetSystemDateAndTimeResponse></s:Body></s:Envelope>"#.to_string()
                } else if req.contains("GetCapabilities") {
                    format!(
                        r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Body><GetCapabilitiesResponse><Capabilities><Media><XAddr>{srv_url}</XAddr></Media></Capabilities></GetCapabilitiesResponse></s:Body></s:Envelope>"#
                    )
                } else if req.contains("GetProfiles") {
                    r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Body><GetProfilesResponse><Profiles token="profile_0"><Name>MainStream</Name><PTZConfiguration token="ptz_0"/><AudioEncoderConfiguration/></Profiles></GetProfilesResponse></s:Body></s:Envelope>"#.to_string()
                } else {
                    r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Body><GetStreamUriResponse><MediaUri><Uri>rtsp://127.0.0.1:554/stream=0</Uri></MediaUri></GetStreamUriResponse></s:Body></s:Envelope>"#.to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/soap+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{xml}",
                    xml.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let client = SoapOnvifClient::new();
        let ep = OnvifEndpoint {
            device_service_uri: Url::parse(&service_url).unwrap(),
            credentials: Some(CameraCredentials::new("root", "12345")),
        };
        let profiles = client.get_profiles(&ep).await.unwrap();
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].token, "profile_0");
        assert!(profiles[0].has_audio_in);
        assert!(profiles[0].ptz_configuration_token.is_some());

        let uri = client.get_stream_uri(&ep, "profile_0").await.unwrap();
        assert_eq!(uri.as_str(), "rtsp://127.0.0.1:554/stream=0");
    }
}
