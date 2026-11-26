use xcmd_protocol::NameRules;

pub fn normalize(path: &str, base: Option<&str>) -> Result<String, String> {
    let path = if path.is_empty() || path == "~" {
        "/".to_owned()
    } else if let Some(rest) = path.strip_prefix("~/") {
        format!("/{rest}")
    } else if let Some(rest) = path.strip_prefix("s3://") {
        let profile = base
            .and_then(profile)
            .ok_or_else(|| "An S3 URL needs a profile as its base".to_owned())?;
        format!("/{profile}/{rest}")
    } else if path.starts_with('/') {
        path.to_owned()
    } else {
        let base = base.ok_or_else(|| "A relative S3 path needs a base".to_owned())?;
        if !base.is_empty() && !base.starts_with('/') {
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
    Ok(if parts.is_empty() {
        String::new()
    } else {
        format!("/{}", parts.join("/"))
    })
}

pub fn parent(path: &str) -> Option<String> {
    if path.is_empty() {
        None
    } else {
        let i = path.rfind('/').expect("normalized path");
        Some(path[..i].into())
    }
}

pub fn profile(path: &str) -> Option<&str> {
    let first = path.strip_prefix('/')?.split('/').next()?;
    first.starts_with('@').then_some(first)
}

pub fn profile_name(component: &str) -> Result<String, String> {
    let encoded = component
        .strip_prefix('@')
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "An AWS profile is required".to_owned())?;
    let name =
        urlencoding::decode(encoded).map_err(|error| format!("Invalid profile name: {error}"))?;
    if profile_component(&name) != component {
        return Err("Invalid AWS profile path".into());
    }
    Ok(name.into_owned())
}

pub fn profile_component(name: &str) -> String {
    format!("@{}", urlencoding::encode(name))
}

pub fn bucket_prefix(path: &str) -> Option<(&str, String)> {
    let mut parts = path.strip_prefix('/')?.splitn(2, '/');
    let _profile = parts.next()?;
    let mut parts = parts.next()?.splitn(2, '/');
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
        assert_eq!(normalize("../../..", Some("/bucket/a")).unwrap(), "");
        assert_eq!(normalize("", None).unwrap(), "");
        assert_eq!(normalize("/", None).unwrap(), "");
        assert_eq!(normalize("@default", Some("")).unwrap(), "/@default");
        assert_eq!(
            normalize("~/bucket/a", Some("/other")).unwrap(),
            "/bucket/a"
        );
        assert_eq!(
            normalize("s3://bucket/a", Some("/@default")).unwrap(),
            "/@default/bucket/a"
        );
        assert!(normalize("s3://bucket/a", None).is_err());
        assert!(normalize("bucket", None).is_err());
        assert_eq!(parent("/bucket/a"), Some("/bucket".into()));
        assert_eq!(parent("/bucket"), Some(String::new()));
        assert_eq!(parent(""), None);
        assert_eq!(
            bucket_prefix("/@default/bucket/a/b"),
            Some(("bucket", "a/b/".into()))
        );
        assert_eq!(bucket_prefix("/"), None);
        assert_eq!(
            profile_name(&profile_component("work/profile")).unwrap(),
            "work/profile"
        );
    }
}
