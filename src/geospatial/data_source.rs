//! Abstract data source layer - handles loading from different backends
//! Local files, Redis, S3, GCS, HTTP, or hybrid

use anyhow::Result;
use std::sync::Arc;

pub use crate::geospatial::config::DataSource;

/// Trait for loading geospatial data from any source
pub trait GeoDataLoader: Send + Sync {
    /// Load raster data at specific tile ID
    /// tile_id format: "40_-74" (lat_lon)
    fn get_tile(&self, tile_id: &str) -> Result<Vec<u8>>;

    /// Load vector data at specific tile ID
    fn get_vector(&self, tile_id: &str) -> Result<String>;

    /// Preload frequently used tiles
    fn preload(&self, tile_ids: &[&str]) -> Result<()>;
}

/// Load from local files
pub struct LocalFileLoader {
    base_path: std::path::PathBuf,
    file_pattern: String,
}

impl LocalFileLoader {
    pub fn new(base_path: std::path::PathBuf, file_pattern: String) -> Self {
        LocalFileLoader {
            base_path,
            file_pattern,
        }
    }

    fn format_path(&self, tile_id: &str) -> std::path::PathBuf {
        let parts: Vec<&str> = tile_id.split('_').collect();
        let lat = parts.first().copied().unwrap_or("0");
        let lon = parts.get(1).copied().unwrap_or("0");

        let filename = self
            .file_pattern
            .replace("{lat}", lat)
            .replace("{lon}", lon);

        self.base_path.join(filename)
    }
}

impl GeoDataLoader for LocalFileLoader {
    fn get_tile(&self, tile_id: &str) -> Result<Vec<u8>> {
        let path = self.format_path(tile_id);
        std::fs::read(&path)
            .map_err(|e| anyhow::anyhow!("Failed to load {}: {}", path.display(), e))
    }

    fn get_vector(&self, tile_id: &str) -> Result<String> {
        let path = self.format_path(tile_id);
        std::fs::read_to_string(&path)
            .map_err(|e| anyhow::anyhow!("Failed to load {}: {}", path.display(), e))
    }

    fn preload(&self, tile_ids: &[&str]) -> Result<()> {
        // Preload tiles into memory or cache
        for tile_id in tile_ids {
            let _ = self.get_tile(tile_id);
        }
        Ok(())
    }
}

/// Load from Redis cache
pub struct RedisLoader {
    client: redis::Client,
    key_prefix: String,
}

impl RedisLoader {
    pub fn new(redis_url: &str, key_prefix: String) -> Result<Self> {
        let client = redis::Client::open(redis_url)?;
        Ok(RedisLoader { client, key_prefix })
    }
}

impl GeoDataLoader for RedisLoader {
    fn get_tile(&self, tile_id: &str) -> Result<Vec<u8>> {
        let mut conn = self.client.get_connection()?;
        let key = format!("{}{}", self.key_prefix, tile_id);
        redis::cmd("GET")
            .arg(&key)
            .query::<Option<Vec<u8>>>(&mut conn)?
            .ok_or_else(|| anyhow::anyhow!("Tile {} not found in Redis", tile_id))
    }

    fn get_vector(&self, tile_id: &str) -> Result<String> {
        let mut conn = self.client.get_connection()?;
        let key = format!("{}{}", self.key_prefix, tile_id);
        redis::cmd("GET")
            .arg(&key)
            .query::<String>(&mut conn)
            .map_err(|e| anyhow::anyhow!("Failed to load from Redis: {}", e))
    }

    fn preload(&self, tile_ids: &[&str]) -> Result<()> {
        let mut conn = self.client.get_connection()?;
        for tile_id in tile_ids {
            let key = format!("{}{}", self.key_prefix, tile_id);
            let _: Option<Vec<u8>> = redis::cmd("GET").arg(&key).query(&mut conn)?;
        }
        Ok(())
    }
}

/// How long one tile download may take, connection included.
const HTTP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const HTTP_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Load from HTTP endpoint with optional local cache
pub struct HttpLoader {
    base_url: String,
    file_pattern: String,
    local_cache_path: Option<std::path::PathBuf>,
    client: reqwest::blocking::Client,
}

impl HttpLoader {
    pub fn new(
        base_url: String,
        file_pattern: String,
        local_cache_path: Option<std::path::PathBuf>,
    ) -> Self {
        // Without a timeout a stalled server blocks the caller forever.
        // (Building only fails where Client::new() would panic too.)
        let client = reqwest::blocking::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .connect_timeout(HTTP_CONNECT_TIMEOUT)
            .build()
            .expect("failed to build the HTTP client");
        HttpLoader {
            base_url,
            file_pattern,
            local_cache_path,
            client,
        }
    }

    fn filename(&self, tile_id: &str) -> String {
        let parts: Vec<&str> = tile_id.split('_').collect();
        let lat = parts.first().copied().unwrap_or("0");
        let lon = parts.get(1).copied().unwrap_or("0");

        self.file_pattern
            .replace("{lat}", lat)
            .replace("{lon}", lon)
    }

    fn format_url(&self, tile_id: &str) -> String {
        format!("{}{}", self.base_url, self.filename(tile_id))
    }

    /// Write `data` to `path` via a temporary file and a rename, so a crash
    /// or a concurrent reader never sees a partly written tile.
    fn write_cache_file(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
        use std::io::Write;

        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

        let dir = path.parent().unwrap_or_else(|| std::path::Path::new("."));
        std::fs::create_dir_all(dir)?;
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let tmp = dir.join(format!(
            ".{}.{}.{}.tmp",
            name,
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let written = (|| {
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(data)?;
            file.sync_all()?;
            std::fs::rename(&tmp, path)
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written
    }
}

impl GeoDataLoader for HttpLoader {
    fn get_tile(&self, tile_id: &str) -> Result<Vec<u8>> {
        let cache_file = self
            .local_cache_path
            .as_ref()
            .map(|cache_path| cache_path.join(self.filename(tile_id)));

        // Try local cache first
        if let Some(cache_file) = &cache_file {
            if cache_file.exists() {
                return std::fs::read(cache_file)
                    .map_err(|e| anyhow::anyhow!("Failed to read cache: {}", e));
            }
        }

        // Download from HTTP. A 404 or 500 is an error, not tile bytes:
        // otherwise the error page would be cached and served for good,
        // and HybridLoader would never try its next source.
        let url = self.format_url(tile_id);
        let response = self
            .client
            .get(&url)
            .send()
            .map_err(|e| anyhow::anyhow!("Failed to download {}: {}", url, e))?
            .error_for_status()
            .map_err(|e| anyhow::anyhow!("Failed to download {}: {}", url, e))?;
        let data = response
            .bytes()
            .map_err(|e| anyhow::anyhow!("Failed to download {}: {}", url, e))?;

        // Save to local cache if configured. A failed write only costs a
        // later re-download, so it does not fail this call.
        if let Some(cache_file) = &cache_file {
            let _ = Self::write_cache_file(cache_file, &data);
        }

        Ok(data.to_vec())
    }

    fn get_vector(&self, tile_id: &str) -> Result<String> {
        let bytes = self.get_tile(tile_id)?;
        String::from_utf8(bytes).map_err(|e| anyhow::anyhow!("Invalid UTF-8: {}", e))
    }

    fn preload(&self, tile_ids: &[&str]) -> Result<()> {
        for tile_id in tile_ids {
            let _ = self.get_tile(tile_id);
        }
        Ok(())
    }
}

/// Hybrid loader - try multiple sources in order
pub struct HybridLoader {
    loaders: Vec<Arc<dyn GeoDataLoader>>,
}

impl HybridLoader {
    pub fn new(loaders: Vec<Arc<dyn GeoDataLoader>>) -> Self {
        HybridLoader { loaders }
    }
}

impl GeoDataLoader for HybridLoader {
    fn get_tile(&self, tile_id: &str) -> Result<Vec<u8>> {
        for loader in &self.loaders {
            if let Ok(data) = loader.get_tile(tile_id) {
                return Ok(data);
            }
        }
        Err(anyhow::anyhow!("Tile {} not found in any source", tile_id))
    }

    fn get_vector(&self, tile_id: &str) -> Result<String> {
        for loader in &self.loaders {
            if let Ok(data) = loader.get_vector(tile_id) {
                return Ok(data);
            }
        }
        Err(anyhow::anyhow!("Tile {} not found in any source", tile_id))
    }

    fn preload(&self, tile_ids: &[&str]) -> Result<()> {
        for loader in &self.loaders {
            let _ = loader.preload(tile_ids);
        }
        Ok(())
    }
}

/// Factory for creating loaders from config
pub fn create_loader(source: &DataSource) -> Result<Arc<dyn GeoDataLoader>> {
    match source {
        DataSource::LocalFile {
            base_path,
            file_pattern,
        } => Ok(Arc::new(LocalFileLoader::new(
            base_path.clone(),
            file_pattern.clone(),
        ))),
        DataSource::Redis { url, key_prefix } => {
            Ok(Arc::new(RedisLoader::new(url, key_prefix.clone())?))
        }
        DataSource::HttpUrl {
            base_url,
            file_pattern,
            local_cache_path,
            ..
        } => Ok(Arc::new(HttpLoader::new(
            base_url.clone(),
            file_pattern.clone(),
            local_cache_path.clone(),
        ))),
        DataSource::Hybrid { sources } => {
            let mut loaders = Vec::new();
            for source in sources {
                loaders.push(create_loader(source)?);
            }
            Ok(Arc::new(HybridLoader::new(loaders)))
        }
        _ => Err(anyhow::anyhow!("S3/GCS loaders not yet implemented")),
    }
}

#[cfg(test)]
mod http_loader_tests {
    use super::*;

    struct Fixed(&'static [u8]);

    impl GeoDataLoader for Fixed {
        fn get_tile(&self, _tile_id: &str) -> Result<Vec<u8>> {
            Ok(self.0.to_vec())
        }
        fn get_vector(&self, _tile_id: &str) -> Result<String> {
            Ok(String::from_utf8_lossy(self.0).into_owned())
        }
        fn preload(&self, _tile_ids: &[&str]) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn an_error_status_is_an_error_and_is_not_cached() {
        let mut server = mockito::Server::new();
        let missing = server
            .mock("GET", "/tiles/40_-74.tif")
            .with_status(404)
            .with_body("<html>Not Found</html>")
            .expect(2)
            .create();
        let cache = tempfile::tempdir().unwrap();
        let loader = HttpLoader::new(
            format!("{}/tiles/", server.url()),
            "{lat}_{lon}.tif".to_string(),
            Some(cache.path().to_path_buf()),
        );

        assert!(loader.get_tile("40_-74").is_err());
        assert!(!cache.path().join("40_-74.tif").exists());
        // Still not cached: the next call asks the server again.
        assert!(loader.get_tile("40_-74").is_err());
        missing.assert();
    }

    #[test]
    fn a_good_tile_is_cached_and_served_from_the_cache() {
        let mut server = mockito::Server::new();
        let tile = server
            .mock("GET", "/tiles/1_2.tif")
            .with_status(200)
            .with_body([7u8, 8, 9])
            .expect(1)
            .create();
        let cache = tempfile::tempdir().unwrap();
        let loader = HttpLoader::new(
            format!("{}/tiles/", server.url()),
            "{lat}_{lon}.tif".to_string(),
            Some(cache.path().to_path_buf()),
        );

        assert_eq!(loader.get_tile("1_2").unwrap(), vec![7, 8, 9]);
        assert_eq!(
            std::fs::read(cache.path().join("1_2.tif")).unwrap(),
            vec![7, 8, 9]
        );
        assert_eq!(loader.get_tile("1_2").unwrap(), vec![7, 8, 9]);
        tile.assert();
        // Only the tile itself is left in the cache folder (no temp files).
        assert_eq!(std::fs::read_dir(cache.path()).unwrap().count(), 1);
    }

    #[test]
    fn hybrid_falls_through_to_the_next_source_on_an_http_error() {
        let mut server = mockito::Server::new();
        let _down = server.mock("GET", "/t/5_6.tif").with_status(503).create();
        let http = HttpLoader::new(
            format!("{}/t/", server.url()),
            "{lat}_{lon}.tif".to_string(),
            None,
        );
        let hybrid = HybridLoader::new(vec![Arc::new(http), Arc::new(Fixed(b"fallback"))]);
        assert_eq!(hybrid.get_tile("5_6").unwrap(), b"fallback".to_vec());
    }
}
