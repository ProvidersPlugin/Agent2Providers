//! 原生 trae/device.rs 的 P-256 SPKI 公钥与 PKCS#8 私钥格式。
//! 仅 SDK 提供随机标量；不启用 p256/std、getrandom、WASI，也不生成伪造设备密钥。

use super::util;
use agent2api_wasm_sdk::{json, Error, Result, Value};
use base64::{engine::general_purpose::STANDARD, Engine};
use p256::{
    ecdsa::{signature::Signer, Signature, SigningKey},
    pkcs8::{DecodePrivateKey, EncodePrivateKey, EncodePublicKey},
};

fn pem(label: &str, bytes: &[u8]) -> String {
    let encoded = STANDARD.encode(bytes);
    let mut out = format!("-----BEGIN {label}-----\n");
    for line in encoded.as_bytes().chunks(64) {
        out.extend(line.iter().map(|byte| char::from(*byte)));
        out.push('\n');
    }
    out.push_str(&format!("-----END {label}-----\n"));
    out
}

fn der(label: &str, value: &str) -> Result<Vec<u8>> {
    let invalid = || Error::http(400, "Trae 设备密钥不是有效 PEM");
    if value.len() > 8192 {
        return Err(invalid());
    }
    let value = value
        .trim()
        .strip_prefix(&format!("-----BEGIN {label}-----"))
        .ok_or_else(invalid)?;
    let value = value
        .strip_suffix(&format!("-----END {label}-----"))
        .ok_or_else(invalid)?;
    let encoded: String = value.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    STANDARD.decode(encoded).map_err(|_| invalid())
}

pub fn generate() -> Result<Value> {
    for _ in 0..16 {
        let mut bytes = util::random(32)?;
        let signing = SigningKey::from_slice(&bytes);
        bytes.fill(0);
        let Ok(key) = signing else {
            continue;
        };
        let public = key
            .verifying_key()
            .to_public_key_der()
            .map_err(|_| Error::http(503, "Trae 设备公钥编码失败"))?;
        let private = key
            .to_pkcs8_der()
            .map_err(|_| Error::http(503, "Trae 设备私钥编码失败"))?;
        return Ok(
            json!({ "devicePublicKey": pem("PUBLIC KEY", public.as_bytes()),
            "devicePrivateKey": pem("PRIVATE KEY", private.as_bytes()) }),
        );
    }
    Err(Error::http(503, "Trae 设备密钥生成失败，请重新登录"))
}

pub fn proof(path: &str, client: &str, refresh: &str, private: &str) -> Result<Value> {
    let mut bytes = der("PRIVATE KEY", private)?;
    let key = SigningKey::from_pkcs8_der(&bytes);
    bytes.fill(0);
    let key = key.map_err(|_| Error::http(400, "Trae 设备私钥不是有效 P-256 PKCS#8"))?;
    let timestamp = util::now()? / 1000;
    let nonce = util::random_hex(16)?;
    let mut text = format!("POST\n{path}\n{client}\n{refresh}\n{timestamp}\n{nonce}").into_bytes();
    let signed: Signature = key.sign(&text);
    text.fill(0);
    Ok(
        json!({ "Signature": STANDARD.encode(signed.to_der().as_bytes()),
        "Timestamp": timestamp, "Nonce": nonce }),
    )
}

pub fn validate(public: &str, private: &str) -> Result<()> {
    if public.is_empty() && private.is_empty() {
        return Ok(());
    }
    if public.is_empty() || private.is_empty() {
        return Err(Error::http(
            400,
            "Trae 设备公钥与私钥必须成对提供；不能补一把新密钥冒充旧绑定",
        ));
    }
    let mut private = der("PRIVATE KEY", private)?;
    let key = SigningKey::from_pkcs8_der(&private);
    private.fill(0);
    let key = key.map_err(|_| Error::http(400, "Trae 设备私钥不是有效 P-256 PKCS#8"))?;
    let actual = key
        .verifying_key()
        .to_public_key_der()
        .map_err(|_| Error::http(400, "Trae 设备公钥无法校验"))?;
    if actual.as_bytes() != der("PUBLIC KEY", public)? {
        return Err(Error::http(
            400,
            "Trae 设备公私钥不匹配，请导入原始成对密钥",
        ));
    }
    Ok(())
}

/// 轻量校验设备密钥形态（长度、PEM 头尾与非空 Base64 DER），不做 P-256 椭圆曲线点乘。
/// 用于高频读取路径；导入/登录/绑定刷新仍必须走 `validate` 做严格成对校验。
#[allow(dead_code)]
pub fn validate_shape(public: &str, private: &str) -> Result<()> {
    if public.is_empty() && private.is_empty() {
        return Ok(());
    }
    if public.is_empty() || private.is_empty() {
        return Err(Error::http(
            400,
            "Trae 设备公钥与私钥必须成对提供；不能补一把新密钥冒充旧绑定",
        ));
    }
    let mut private_der = der("PRIVATE KEY", private)?;
    let private_ok = !private_der.is_empty();
    private_der.fill(0);
    if !private_ok {
        return Err(Error::http(400, "Trae 设备私钥不是有效 P-256 PKCS#8"));
    }
    let public_der = der("PUBLIC KEY", public)?;
    if public_der.is_empty() {
        return Err(Error::http(400, "Trae 设备公钥无法校验"));
    }
    Ok(())
}

pub fn is_15_digits(value: &str) -> bool {
    value.len() == 15
        && value.bytes().all(|b| b.is_ascii_digit())
        && !value.starts_with('0')
}

pub fn is_64_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn is_old_shape(secret: &Value) -> bool {
    let device_id = util::text(secret, &["deviceId"]);
    let machine_id = util::text(secret, &["machineId"]);
    !is_15_digits(&device_id) || !is_64_hex(&machine_id)
}

fn fallback_seed(secret: &Value) -> String {
    let uid = util::text(secret, &["uid"]);
    if !uid.is_empty() {
        return uid;
    }
    let token = util::text(secret, &["accessToken", "refreshToken"]);
    if token.is_empty() {
        return String::new();
    }
    util::digest(format!("trae-cn-seed\0{token}").as_bytes())
}

/// 由账号原设备标识确定性派生 15 位数字 deviceId（首位非 0），与 Trae CN 官方客户端形态一致。
/// 当手动仅贴入令牌导入且 deviceId/uid 均为空时，回退使用令牌本地哈希作为稳定种子。
pub fn ug_device_id(secret: &Value) -> String {
    let id = util::text(secret, &["deviceId"]);
    if is_15_digits(&id) {
        return id;
    }
    let seed = fallback_seed(secret);
    if id.is_empty() && seed.is_empty() {
        return id;
    }
    let hash = util::digest(format!("trae-cn-device\0{id}\0{seed}").as_bytes());
    let mut rem: u128 = 0;
    for byte in hash.as_bytes().iter().take(30) {
        let nibble = match *byte {
            b'0'..=b'9' => (*byte - b'0') as u128,
            b'a'..=b'f' => (*byte - b'a' + 10) as u128,
            b'A'..=b'F' => (*byte - b'A' + 10) as u128,
            _ => 0,
        };
        rem = (rem * 16 + nibble) % 900_000_000_000_000;
    }
    (100_000_000_000_000u128 + rem).to_string()
}

/// 由账号原设备标识确定性派生聊天用 15 位 deviceId + 64 位十六进制 machineId。
/// 不修改持久化凭据（刷新令牌仍绑定原设备），用于旧形态或缺失设备字段的账号出站聊天请求头。
pub fn chat_device_secret(secret: &Value) -> Option<Value> {
    let current_device = util::text(secret, &["deviceId"]);
    let current_machine = util::text(secret, &["machineId"]);
    let seed = fallback_seed(secret);
    let next_device = ug_device_id(secret);
    if !is_15_digits(&next_device) {
        return None;
    }
    let next_machine = if is_64_hex(&current_machine) {
        current_machine.clone()
    } else if current_machine.is_empty() && seed.is_empty() {
        return None;
    } else {
        util::digest(format!("trae-cn-machine\0{current_machine}\0{seed}").as_bytes())
    };
    if next_device == current_device && next_machine == current_machine {
        return None;
    }
    let mut derived = secret.clone();
    derived["deviceId"] = json!(next_device);
    derived["machineId"] = json!(next_machine);
    Some(derived)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keypair_from_seed(seed: u8) -> (String, String) {
        let scalar = [seed; 32];
        let key = SigningKey::from_slice(&scalar).expect("valid p256 scalar");
        let public = key.verifying_key().to_public_key_der().expect("spki der");
        let private = key.to_pkcs8_der().expect("pkcs8 der");
        (
            pem("PUBLIC KEY", public.as_bytes()),
            pem("PRIVATE KEY", private.as_bytes()),
        )
    }

    #[test]
    fn validate_shape_vs_validate() {
        // 空对：均放行
        assert!(validate_shape("", "").is_ok());
        assert!(validate("", "").is_ok());

        let (pub_a, priv_a) = keypair_from_seed(3);
        let (pub_b, _) = keypair_from_seed(4);

        // 单边缺省：错误信息与状态码完全一致
        let shape_err = validate_shape(&pub_a, "").unwrap_err();
        let strict_err = validate(&pub_a, "").unwrap_err();
        assert_eq!(shape_err.status, strict_err.status);
        assert_eq!(shape_err.message, strict_err.message);
        let shape_err = validate_shape("", &priv_a).unwrap_err();
        let strict_err = validate("", &priv_a).unwrap_err();
        assert_eq!(shape_err.status, strict_err.status);
        assert_eq!(shape_err.message, strict_err.message);

        // 非法 PEM 或超长：均拦截
        assert!(validate_shape("bad", &priv_a).is_err());
        assert!(validate("bad", &priv_a).is_err());
        assert!(validate_shape(&pub_a, "bad").is_err());
        assert!(validate(&pub_a, "bad").is_err());
        let empty_der_priv = pem("PRIVATE KEY", &[]);
        let empty_der_pub = pem("PUBLIC KEY", &[]);
        assert!(validate_shape(&pub_a, &empty_der_priv).is_err());
        assert!(validate_shape(&empty_der_pub, &priv_a).is_err());

        // 格式合法但不匹配的密钥对：shape 放行，strict 拦截
        assert!(validate_shape(&pub_b, &priv_a).is_ok());
        assert!(validate(&pub_b, &priv_a).is_err());

        // 合法成对密钥：均放行
        assert!(validate_shape(&pub_a, &priv_a).is_ok());
        assert!(validate(&pub_a, &priv_a).is_ok());
    }

    #[test]
    fn derives_stable_15_digit_and_64_hex_for_missing_or_old_shape_credentials() {
        let bare_token = json!({ "accessToken": "eyJ.bare.token" });
        assert!(is_old_shape(&bare_token));
        let derived_bare = chat_device_secret(&bare_token).expect("bare token must derive device");
        assert!(is_15_digits(derived_bare["deviceId"].as_str().unwrap()));
        assert!(is_64_hex(derived_bare["machineId"].as_str().unwrap()));
        assert_eq!(
            chat_device_secret(&bare_token).unwrap()["deviceId"],
            derived_bare["deviceId"]
        );

        let missing_machine = json!({
            "uid": "12345",
            "deviceId": "123456789012345",
            "accessToken": "tok"
        });
        assert!(is_old_shape(&missing_machine));
        let derived_mid = chat_device_secret(&missing_machine).expect("missing machineId must derive");
        assert_eq!(derived_mid["deviceId"], json!("123456789012345"));
        assert!(is_64_hex(derived_mid["machineId"].as_str().unwrap()));

        let valid = json!({
            "uid": "12345",
            "deviceId": "123456789012345",
            "machineId": "a".repeat(64),
            "accessToken": "tok"
        });
        assert!(!is_old_shape(&valid));
        assert!(chat_device_secret(&valid).is_none());
    }
}