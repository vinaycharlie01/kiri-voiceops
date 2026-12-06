//! Container images in local cache and registries.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerImage {
    pub id: String,
    pub repository: String,
    pub tag: String,
    pub size_bytes: u64,
    pub created_unix: i64,
}

impl ContainerImage {
    pub fn short_id(&self) -> &str {
        let trimmed = self.id.strip_prefix("sha256:").unwrap_or(&self.id);
        if trimmed.len() >= 12 {
            &trimmed[..12]
        } else {
            trimmed
        }
    }

    pub fn formatted_size(&self) -> String {
        let mb = self.size_bytes as f64 / (1024.0 * 1024.0);
        if mb >= 1024.0 {
            format!("{:.2} GB", mb / 1024.0)
        } else {
            format!("{:.1} MB", mb)
        }
    }
}
