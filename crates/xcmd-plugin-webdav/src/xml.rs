//! `207 Multi-Status` answers (RFC 4918): each response's href and the
//! properties it was given. Element names are matched without their
//! namespace prefix (servers use `D:`, `d:`, `lp1:`…).

use quick_xml::events::Event;
use quick_xml::Reader;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Item {
    /// As the server wrote it (percent-encoded; a path or a whole URL).
    pub href: String,
    pub collection: bool,
    pub size: Option<u64>,
    pub mtime: Option<i64>,
    pub etag: Option<String>,
    /// The properties a `200` propstat named (`lastmodified`…).
    pub ok: Vec<String>,
}

#[derive(Default)]
struct PropStat {
    collection: bool,
    size: Option<u64>,
    mtime: Option<i64>,
    etag: Option<String>,
    status: String,
    names: Vec<String>,
}

fn entity(name: &[u8]) -> Option<String> {
    Some(match name {
        b"amp" => "&".into(),
        b"lt" => "<".into(),
        b"gt" => ">".into(),
        b"quot" => "\"".into(),
        b"apos" => "'".into(),
        _ => {
            let text = std::str::from_utf8(name).ok()?.strip_prefix('#')?;
            let code = match text.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => text.parse().ok()?,
            };
            char::from_u32(code)?.to_string()
        }
    })
}

pub fn multistatus(xml: &str) -> Result<Vec<Item>, String> {
    let mut reader = Reader::from_str(xml);
    let mut path: Vec<Vec<u8>> = Vec::new();
    let mut text = String::new();
    let mut items = Vec::new();
    let mut item: Option<Item> = None;
    let mut stat: Option<PropStat> = None;
    loop {
        let event = reader.read_event().map_err(|e| format!("The server's answer isn't XML: {e}"))?;
        match event {
            Event::Start(e) => {
                let name = e.local_name().as_ref().to_ascii_lowercase();
                match name.as_slice() {
                    b"response" => item = Some(Item::default()),
                    b"propstat" => stat = Some(PropStat::default()),
                    b"collection" if path.last().is_some_and(|p| p == b"resourcetype") => {
                        if let Some(s) = stat.as_mut() {
                            s.collection = true;
                        }
                    }
                    _ => {}
                }
                path.push(name);
                text.clear();
            }
            Event::Empty(e) => {
                let name = e.local_name().as_ref().to_ascii_lowercase();
                if let Some(s) = stat.as_mut() {
                    if name == b"collection" && path.last().is_some_and(|p| p == b"resourcetype") {
                        s.collection = true;
                    } else if path.last().is_some_and(|p| p == b"prop") {
                        s.names.push(String::from_utf8_lossy(&name).into_owned());
                    }
                }
            }
            Event::Text(t) => text.push_str(&t.decode().map_err(|e| e.to_string())?),
            Event::CData(t) => text.push_str(&String::from_utf8_lossy(&t)),
            Event::GeneralRef(r) => text.push_str(&entity(&r).unwrap_or_default()),
            Event::End(_) => {
                let Some(name) = path.pop() else { break };
                let value = std::mem::take(&mut text).trim().to_owned();
                let parent_is_prop = path.last().is_some_and(|p| p == b"prop");
                match name.as_slice() {
                    b"href" if path.last().is_some_and(|p| p == b"response") => {
                        if let Some(i) = item.as_mut() {
                            i.href = value;
                        }
                    }
                    b"status" if path.last().is_some_and(|p| p == b"propstat") => {
                        if let Some(s) = stat.as_mut() {
                            s.status = value;
                        }
                    }
                    b"propstat" => {
                        if let (Some(s), Some(i)) = (stat.take(), item.as_mut()) {
                            if s.status.split_whitespace().nth(1).is_some_and(|code| code.starts_with('2')) {
                                i.collection |= s.collection;
                                i.size = i.size.or(s.size);
                                i.mtime = i.mtime.or(s.mtime);
                                i.etag = i.etag.clone().or(s.etag);
                                i.ok.extend(s.names);
                            }
                        }
                    }
                    b"response" => items.extend(item.take()),
                    prop if parent_is_prop => {
                        if let Some(s) = stat.as_mut() {
                            match prop {
                                b"getcontentlength" => s.size = value.parse().ok(),
                                b"getlastmodified" => s.mtime = httpdate::parse_http_date(&value).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64),
                                b"getetag" => s.etag = Some(value).filter(|e| !e.is_empty()),
                                _ => {}
                            }
                            s.names.push(String::from_utf8_lossy(prop).into_owned());
                        }
                    }
                    _ => {}
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apache_and_nextcloud_answers() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:" xmlns:lp1="DAV:">
<D:response><D:href>/dav/</D:href><D:propstat><D:prop><lp1:resourcetype><D:collection/></lp1:resourcetype>
<lp1:getlastmodified>Tue, 14 Nov 2023 22:13:20 GMT</lp1:getlastmodified></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>
<D:response><D:href>/dav/R%26D%20notes.txt</D:href><D:propstat><D:prop><lp1:resourcetype/><lp1:getcontentlength>42</lp1:getcontentlength>
<lp1:getetag>"2a-60a"</lp1:getetag></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat>
<D:propstat><D:prop><D:quota/></D:prop><D:status>HTTP/1.1 404 Not Found</D:status></D:propstat></D:response>
<d:response xmlns:d="DAV:"><d:href>https://cloud.example.com/dav/a&amp;b/</d:href><d:propstat><d:prop><d:resourcetype><d:collection></d:collection></d:resourcetype><d:getetag>&quot;6553f2a0&quot;</d:getetag></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>
</D:multistatus>"#;
        let items = multistatus(xml).unwrap();
        assert_eq!(items.len(), 3);
        assert!(items[0].collection && items[0].mtime == Some(1_700_000_000));
        assert_eq!((items[1].href.as_str(), items[1].size, items[1].etag.as_deref(), items[1].collection), ("/dav/R%26D%20notes.txt", Some(42), Some("\"2a-60a\""), false));
        assert!(!items[1].ok.contains(&"quota".to_owned()));
        assert_eq!((items[2].href.as_str(), items[2].etag.as_deref(), items[2].collection), ("https://cloud.example.com/dav/a&b/", Some("\"6553f2a0\""), true));
        assert!(multistatus("<not xml").is_err() || multistatus("<not xml").unwrap().is_empty());
    }

    #[test]
    fn proppatch_answers() {
        let ok = r#"<d:multistatus xmlns:d="DAV:"><d:response><d:href>/f</d:href><d:propstat><d:prop><d:lastmodified/></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>"#;
        assert!(multistatus(ok).unwrap()[0].ok.contains(&"lastmodified".to_owned()));
        let refused = ok.replace("200 OK", "403 Forbidden");
        assert!(multistatus(&refused).unwrap()[0].ok.is_empty());
    }
}
