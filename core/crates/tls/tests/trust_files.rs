//! 信任文件的读取。预检结论必须与实际握手一致：预检通过却连不上，或文件残缺却没有提示，都是错误。

mod support;

use rcgen::CertificateParams;
use rustls::pki_types::{CertificateDer, pem::PemObject};
use support::*;
use twinferry_tls::{Trust, check_pem};

fn text(pem: &[u8]) -> String {
    std::str::from_utf8(pem).unwrap().trim().to_owned()
}

/// 每行正文前加缩进，起止标记不变。
fn indent_body(pem: &str) -> String {
    let lines = pem.lines().map(|line| if line.starts_with('-') { line.to_owned() } else { format!("  {line}") });
    lines.collect::<Vec<_>>().join("\n")
}

#[tokio::test]
async fn preflight_agrees_with_what_the_handshake_reads() {
    const BOM: &str = "\u{feff}";
    let pem = text(CA);
    let other = text(WRONG_CA) + "\n";
    let broken = "-----BEGIN OTHER-----\n!!!!\n-----END OTHER-----\n";
    let relabel = |text: &str, label: &str| text.replace("CERTIFICATE", label);
    let mut corrupt = CA.to_vec();
    let body = corrupt.iter().position(|byte| *byte == b'\n').unwrap() + 1;
    corrupt[body] |= 0x80;
    let cut = &pem[..200];
    let cases: Vec<(&str, Vec<u8>, bool)> = vec![
        ("首行 BOM、CRLF、末行无换行", (BOM.to_owned() + &pem.replace('\n', "\r\n")).into(), true),
        ("独立注释行和证书束", format!("{other}# 信任证书\n{pem}").into(), true),
        ("尾部注释内的标记", format!("{other}{pem}\n# -----BEGIN CERTIFICATE-----\n").into(), true),
        ("带 BOM 的第二张证书", format!("{other}{BOM}{pem}").into(), true),
        ("正文缩进", indent_body(&pem).into(), true),
        ("X509 标签", relabel(&pem, "X509 CERTIFICATE").into(), true),
        ("TRUSTED 标签", relabel(&pem, "TRUSTED CERTIFICATE").into(), true),
        ("BEGIN 前有缩进", format!(" {pem}").into(), false),
        ("END 后同一行有其他文本", format!("{pem}extra").into(), false),
        ("正文含高位字节", corrupt, false),
        ("前置不可解 PEM", format!("{broken}{pem}").into(), false),
        ("证书束中途停止解析", format!("{other}{broken}{pem}").into(), false),
        ("中间证书截断后还有完整证书", format!("{other}{cut}\n{pem}").into(), false),
        ("第二张证书首行缩进", format!("{other} {pem}").into(), false),
        ("第二张证书整段缩进", (other.clone() + "  " + &pem.replace('\n', "\n  ")).into(), false),
        ("两张证书之间没有换行", format!("{}{pem}", other.trim_end()).into(), false),
        ("尾证书结束行截断", format!("{other}{}", &pem[..pem.len() - 1]).into(), false),
        ("带 BOM 的尾证书正文截断", format!("{other}{BOM}{cut}").into(), false),
        ("X509 尾证书缺少结束行", format!("{other}{}", relabel(cut, "X509 CERTIFICATE")).into(), false),
        ("TRUSTED 尾证书缺少结束行", format!("{other}{}", relabel(cut, "TRUSTED CERTIFICATE")).into(), false),
    ];
    assert_eq!(cases.len(), 20);
    let (listener, port) = listen().await;
    let tls = exit();
    for (case, data, valid) in cases {
        assert_eq!(check_pem(&data).is_ok(), valid, "{case}");
        let attempt = Attempt { trust: Trust::from_pem(&data), ..Attempt::to(port) };
        let (outcome, _) = tokio::join!(attempt.outcome(), accept(&listener, &tls));
        assert_eq!(outcome, if valid { "OK" } else { "UNABLE_TO_VERIFY_LEAF_SIGNATURE" }, "{case}");
    }
}

#[tokio::test]
async fn one_good_certificate_does_not_hide_later_damage() {
    let (pem, other) = (text(CA), text(WRONG_CA));
    let damaged = format!("{pem}\n{}", &other[..200]);
    let fault = check_pem(damaged.as_bytes()).unwrap_err();
    assert_eq!((fault.code(), fault.field.as_deref()), ("ERR_CONFIG", Some("caFile")));
    assert_eq!(fault.to_string(), "请选择 PEM 格式的信任证书。");
    // 握手只需要第一张证书，所以必须由预检发现损坏。
    let (listener, port) = listen().await;
    let tls = exit();
    let attempt = Attempt { trust: Trust::from_pem(damaged.as_bytes()), ..Attempt::to(port) };
    let (outcome, _) = tokio::join!(attempt.outcome(), accept(&listener, &tls));
    assert_eq!(outcome, "OK");
}

/// 证书束里常有用不上的旧根证书。读不懂的只是它自己不能用，读不出的才说明文件已经损坏。
#[tokio::test]
async fn an_unusable_certificate_does_not_hide_the_ones_after_it() {
    // 首个时间写成 2020-01-01 00:00 +0000，长度足够而写法不规范。
    let offset = |fields: &mut Vec<Vec<u8>>| {
        fields[4] = wrap(0x30, &[&[0x17, 17][..], b"200101000000+0000", &[0x17, 13], b"491231235959Z"].concat());
    };
    let short = |fields: &mut Vec<Vec<u8>>| {
        fields[4] = wrap(0x30, &[&[0x17, 11][..], b"2001010000Z", &[0x17, 13], b"491231235959Z"].concat());
    };
    let garbled = |params: &mut CertificateParams| {
        params.custom_extensions = vec![extension(&[2, 5, 29, 31], false, &[0x30, 4, 0x30, 2, 5, 0])];
    };
    let odd = Identity::issue(None, authority("旧根")).rewrite(None, offset);
    let mut params = authority("旧根");
    garbled(&mut params);
    let unreadable = Identity::issue(None, authority("旧根")).rewrite(None, short);
    let (listener, port) = listen().await;
    let tls = exit();
    for (case, first, valid) in [
        ("时间带偏移", odd, true),
        ("扩展编码有误", Identity::issue(None, params), true),
        ("时间没有秒", unreadable, false),
    ] {
        let data = first.pem() + &text(CA);
        assert_eq!(check_pem(data.as_bytes()).is_ok(), valid, "{case}");
        let attempt = Attempt { trust: Trust::from_pem(data.as_bytes()), ..Attempt::to(port) };
        let (outcome, _) = tokio::join!(attempt.outcome(), accept(&listener, &tls));
        assert_eq!(outcome, if valid { "OK" } else { "UNABLE_TO_VERIFY_LEAF_SIGNATURE" }, "{case}");
    }
}

#[test]
fn preflight_requires_certificates_and_nothing_undecodable() {
    let pem = text(CA) + "\n";
    let key = text(KEY) + "\n";
    let der = CertificateDer::from_pem_slice(CA).unwrap();
    let lines: Vec<_> = pem.lines().collect();
    let body = lines[1..lines.len() - 1].concat();
    let wrapped = |width: usize| {
        let lines: Vec<_> = body.as_bytes().chunks(width).map(|line| std::str::from_utf8(line).unwrap()).collect();
        format!("-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n", lines.join("\n"))
    };
    assert!(pem.contains("YrY="));
    for (case, data, valid) in [
        ("空文件", String::new(), false),
        ("不是 PEM", "hello\n".into(), false),
        ("只有私钥", key.clone(), false),
        ("没有正文", "-----BEGIN CERTIFICATE-----\n-----END CERTIFICATE-----\n".into(), false),
        ("不是证书的内容", support::pem("CERTIFICATE", b"\x30\x03\x02\x01\x00"), false),
        ("证书后有多余数据", support::pem("CERTIFICATE", &[&der[..], &[0]].concat()), false),
        ("夹杂完好的其他段", format!("{key}{pem}{key}"), true),
        ("单行正文", wrapped(body.len()), true),
        ("76 列正文", wrapped(76), true),
        ("首行后的空行", pem.replacen('\n', "\n\n", 1), true),
        ("空行后的正文不是 64 列", wrapped(76).replacen('\n', "\n\n", 1), false),
        ("正文中的空行", format!("{}\n\n{}\n", lines[..4].join("\n"), lines[4..].join("\n")), false),
        ("末尾有多余的比特", pem.replace("YrY=", "YrZ="), true),
        ("起止标签不同", pem.replacen("CERTIFICATE", "X509 CERTIFICATE", 1), false),
        ("标记的大小写", pem.replace("CERTIFICATE", "certificate"), false),
        ("行内回车后的标记", format!("{pem}# 说明\r-----BEGIN CERTIFICATE-----\n"), false),
        ("只有结束行", format!("{pem}-----END CERTIFICATE-----\n"), false),
    ] {
        assert_eq!(check_pem(data.as_bytes()).is_ok(), valid, "{case}");
    }
}
