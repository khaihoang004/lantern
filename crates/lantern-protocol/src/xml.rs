use crate::{ProtocolError, Result};

/// Extract the text inside `<tag>...</tag>` from a GameStream/Sunshine XML response.
pub fn xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open_prefix = format!("<{tag}");
    let start_tag = xml.find(&open_prefix)?;
    let rest = &xml[start_tag + open_prefix.len()..];
    // Handle `<tag>` or `<tag attr="...">` vs `<tag/>`
    let gt_pos = rest.find('>')?;
    if gt_pos > 0 && rest.as_bytes()[gt_pos - 1] == b'/' {
        return Some(String::new());
    }
    let after_open = &rest[gt_pos + 1..];
    let close = format!("</{tag}>");
    let end = after_open.find(&close)?;
    Some(decode_xml_entities(after_open[..end].trim()))
}

pub fn xml_hex_bytes(xml: &str, tag: &str) -> Option<Vec<u8>> {
    let hex_str = xml_tag(xml, tag)?;
    if hex_str.is_empty() {
        return None;
    }
    hex::decode(hex_str.trim()).ok()
}

/// Check `<root status_code="200">` on GameStream/Sunshine XML responses.
pub fn verify_status(xml: &str) -> Result<()> {
    let code = xml_attr(xml, "root", "status_code")
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or(-1);
    if code == 200 {
        return Ok(());
    }
    let msg = xml_attr(xml, "root", "status_message").unwrap_or_else(|| "Host returned error".into());
    Err(ProtocolError::HostHttp { code, message: msg })
}

pub fn xml_attr(xml: &str, tag: &str, attr: &str) -> Option<String> {
    let open = format!("<{tag}");
    let pos = xml.find(&open)?;
    let slice = &xml[pos..];
    let end = slice.find('>')?;
    let header = &slice[..end];
    let needle = format!("{attr}=\"");
    let a_pos = header.find(&needle)?;
    let val_start = &header[a_pos + needle.len()..];
    let v_end = val_start.find('"')?;
    Some(decode_xml_entities(&val_start[..v_end]))
}

/// Parse `<App>` elements from `/applist`.
pub fn parse_app_list(xml: &str) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    let mut cursor = xml;
    while let Some(start) = cursor.find("<App>") {
        let rest = &cursor[start + 5..];
        let Some(end) = rest.find("</App>") else {
            break;
        };
        let block = &rest[..end];
        if let (Some(id_str), Some(title)) = (xml_tag(block, "ID"), xml_tag(block, "AppTitle")) {
            if let Ok(id) = id_str.parse::<u32>() {
                out.push((id, title));
            }
        }
        cursor = &rest[end + 6..];
    }
    out
}

fn decode_xml_entities(input: &str) -> String {
    input
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_serverinfo_and_applist_xml() {
        let server_xml = r#"<?xml version="1.0" encoding="utf-8"?>
<root status_code="200">
  <hostname>Gaming-PC</hostname>
  <appversion>7.1.431.0</appversion>
  <HttpsPort>47984</HttpsPort>
  <PairStatus>1</PairStatus>
  <state>SUNSHINE_SERVER_FREE</state>
</root>"#;
        assert!(verify_status(server_xml).is_ok());
        assert_eq!(xml_tag(server_xml, "hostname").as_deref(), Some("Gaming-PC"));
        assert_eq!(xml_tag(server_xml, "HttpsPort").as_deref(), Some("47984"));

        let apps_xml = r#"<root status_code="200"><App><ID>101</ID><AppTitle>Desktop &amp; Games</AppTitle></App><App><ID>102</ID><AppTitle>Steam</AppTitle></App></root>"#;
        let apps = parse_app_list(apps_xml);
        assert_eq!(
            apps,
            vec![(101, "Desktop & Games".to_string()), (102, "Steam".to_string())]
        );
    }
}
