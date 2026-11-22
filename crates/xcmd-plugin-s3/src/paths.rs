use xcmd_protocol::NameRules;

pub fn normalize(path: &str, base: Option<&str>) -> Result<String, String> {
    let path = if path == "~" {
        "/".to_owned()
    } else if let Some(rest) = path.strip_prefix("~/") {
        format!("/{rest}")
    } else if let Some(rest) = path.strip_prefix("s3://") {
        format!("/{rest}")
    } else if path.starts_with('/') {
        path.to_owned()
    } else {
        let base = base.ok_or_else(|| "A relative S3 path needs a base".to_owned())?;
        if !base.starts_with('/') {
            return Err("The base is not an absolute S3 path".into());
        }
        format!("{base}/{path}")
    };
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ => {
                NameRules::basic("/").check(part)?;
                parts.push(part);
            }
        }
    }
    Ok(format!("/{}", parts.join("/")))
}

pub fn parent(path: &str) -> Option<String> {
    if path == "/" {
        None
    } else {
        let i = path.rfind('/').expect("normalized path");
        Some(if i == 0 { "/".into() } else { path[..i].into() })
    }
}

pub fn bucket_prefix(path: &str) -> Option<(&str, String)> {
    let mut parts = path.strip_prefix('/')?.splitn(2, '/');
    let bucket = parts.next()?;
    if bucket.is_empty() {
        return None;
    }
    let prefix = parts.next().map_or_else(String::new, |p| format!("{p}/"));
    Some((bucket, prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_paths_and_parents() {
        assert_eq!(normalize("/bucket/a//b/../", None).unwrap(), "/bucket/a");
        assert_eq!(
            normalize("../other", Some("/bucket/a")).unwrap(),
            "/bucket/other"
        );
        assert_eq!(normalize("../../..", Some("/bucket/a")).unwrap(), "/");
        assert_eq!(
            normalize("~/bucket/a", Some("/other")).unwrap(),
            "/bucket/a"
        );
        assert_eq!(normalize("s3://bucket/a", None).unwrap(), "/bucket/a");
        assert!(normalize("bucket", None).is_err());
        assert_eq!(parent("/bucket/a"), Some("/bucket".into()));
        assert_eq!(parent("/bucket"), Some("/".into()));
        assert_eq!(parent("/"), None);
        assert_eq!(
            bucket_prefix("/bucket/a/b"),
            Some(("bucket", "a/b/".into()))
        );
        assert_eq!(bucket_prefix("/"), None);
    }
}
