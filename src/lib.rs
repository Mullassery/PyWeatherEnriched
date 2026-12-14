use pyo3::prelude::*;

mod cache;
mod enhanced_cache;
mod enricher;
mod geocoder;
mod http_retry;
mod python_bindings;
mod types;
// Elevation/UHI/reverse-geocoding/data-source building blocks. The pure
// elevation helpers plus the local-file reverse-geocoding and UHI services
// are exposed to Python below (see `geospatial::python_api`); the tile-backed
// SRTM lookup and the deliberately-unimplemented optional layers are not, so
// `allow(dead_code)` stays to avoid pretending the rest is shipped.
#[allow(dead_code)]
mod geospatial;

pub use cache::Cache;
pub use enhanced_cache::{CacheStats, DateRange, EnhancedCache, LocationProximity};
pub use enricher::WeatherEnricher;
pub use geocoder::Geocoder;
pub use geospatial::python_api::{
    PyFloodRiskLayer, PyReverseGeocoder, PySoilLayer, PyUrbanHeatIsland, PyVegetationLayer,
};
pub use python_bindings::EnrichmentBuilder;

// The compiled name here (`_pyweatherenriched`) must match the last path
// component of `[tool.maturin] module-name` in pyproject.toml
// ("pyweatherenriched._pyweatherenriched"): Python's import machinery looks
// for a `PyInit_<last-component>` symbol. The pure-Python
// `python/pyweatherenriched/__init__.py` re-exports the real classes from
// this native submodule, giving the package a normal mixed Rust/Python
// (maturin) layout instead of the native module masquerading as the
// top-level package.
/// Sea-level temperature adjustment for an elevation (`-0.65°C` per 100 m).
#[pyfunction]
fn lapse_rate_adjustment(elevation_m: f64) -> f64 {
    geospatial::elevation::lapse_rate_adjustment_c(elevation_m as f32) as f64
}

/// Terrain roughness bucket for wind exposure at an elevation.
#[pyfunction]
fn terrain_roughness(elevation_m: f64) -> f64 {
    geospatial::elevation::terrain_roughness(elevation_m as f32) as f64
}

#[pymodule]
fn _pyweatherenriched(_py: Python, m: &pyo3::Bound<pyo3::types::PyModule>) -> PyResult<()> {
    m.add_class::<PyWeatherEnricher>()?;
    m.add_class::<PyEnrichedRow>()?;
    m.add_class::<PyEnhancedCache>()?;
    m.add_class::<PyCacheStats>()?;
    m.add_class::<EnrichmentBuilder>()?;
    m.add_class::<PyReverseGeocoder>()?;
    m.add_class::<PyUrbanHeatIsland>()?;
    m.add_class::<PyVegetationLayer>()?;
    m.add_class::<PySoilLayer>()?;
    m.add_class::<PyFloodRiskLayer>()?;
    m.add_function(wrap_pyfunction!(lapse_rate_adjustment, m)?)?;
    m.add_function(wrap_pyfunction!(terrain_roughness, m)?)?;
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    Ok(())
}

#[pyclass(name = "WeatherEnricher")]
pub struct PyWeatherEnricher {
    inner: WeatherEnricher,
}

#[pymethods]
impl PyWeatherEnricher {
    #[new]
    #[pyo3(signature = (cache_size=None))]
    fn new(cache_size: Option<usize>) -> PyResult<Self> {
        let inner = WeatherEnricher::new(cache_size.unwrap_or(1000))
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))?;
        Ok(PyWeatherEnricher { inner })
    }

    fn enrich_row(
        &mut self,
        location: String,
        timestamp: String,
        py: Python,
    ) -> PyResult<Py<PyAny>> {
        match self.inner.enrich(&location, &timestamp) {
            Ok(result) => {
                let dict = pyo3::types::PyDict::new(py);
                dict.set_item("location", result.location)?;
                dict.set_item("latitude", result.latitude)?;
                dict.set_item("longitude", result.longitude)?;
                dict.set_item("temperature", result.temperature)?;
                dict.set_item("humidity", result.humidity)?;
                dict.set_item("condition", result.condition)?;
                dict.set_item("timestamp", result.timestamp)?;
                Ok(dict.into())
            }
            Err(e) => Err(PyErr::new::<pyo3::exceptions::PyRuntimeError, _>(
                e.to_string(),
            )),
        }
    }

    fn enrich_batch(&mut self, rows: Vec<(String, String)>, py: Python) -> PyResult<Py<PyAny>> {
        let mut results = Vec::new();
        for (location, timestamp) in rows {
            match self.inner.enrich(&location, &timestamp) {
                Ok(result) => {
                    let dict = pyo3::types::PyDict::new(py);
                    dict.set_item("location", result.location)?;
                    dict.set_item("latitude", result.latitude)?;
                    dict.set_item("longitude", result.longitude)?;
                    dict.set_item("temperature", result.temperature)?;
                    dict.set_item("humidity", result.humidity)?;
                    dict.set_item("condition", result.condition)?;
                    dict.set_item("timestamp", result.timestamp)?;
                    results.push(dict.into_any().unbind());
                }
                Err(e) => {
                    // Keep the real reason: callers classify failures (bad
                    // timestamp, unknown place, service down) from it.
                    let dict = pyo3::types::PyDict::new(py);
                    dict.set_item("location", location)?;
                    dict.set_item("timestamp", timestamp)?;
                    dict.set_item("error", e.to_string())?;
                    results.push(dict.into_any().unbind());
                }
            }
        }
        Ok(pyo3::types::PyList::new(py, &results)?.into())
    }

    fn cache_stats(&self, py: Python) -> PyResult<Py<PyAny>> {
        let dict = pyo3::types::PyDict::new(py);
        let stats = self.inner.cache_stats();
        dict.set_item("hits", stats.0)?;
        dict.set_item("misses", stats.1)?;
        dict.set_item("size", stats.2)?;
        Ok(dict.into())
    }

    /// Historical backfill: fetch every observed hourly weather record for
    /// `location` across `[start_date, end_date]` (inclusive, "YYYY-MM-DD")
    /// in a single request, instead of calling `enrich_row`/`enrich_batch`
    /// once per day.
    fn enrich_range(
        &mut self,
        location: String,
        start_date: String,
        end_date: String,
        py: Python,
    ) -> PyResult<Py<PyAny>> {
        match self.inner.enrich_range(&location, &start_date, &end_date) {
            Ok(results) => {
                let rows: Vec<Py<PyAny>> = results
                    .into_iter()
                    .map(|result| -> PyResult<Py<PyAny>> {
                        let dict = pyo3::types::PyDict::new(py);
                        dict.set_item("location", result.location)?;
                        dict.set_item("latitude", result.latitude)?;
                        dict.set_item("longitude", result.longitude)?;
                        dict.set_item("temperature", result.temperature)?;
                        dict.set_item("humidity", result.humidity)?;
                        dict.set_item("condition", result.condition)?;
                        dict.set_item("timestamp", result.timestamp)?;
                        Ok(dict.into_any().unbind())
                    })
                    .collect::<PyResult<Vec<_>>>()?;
                Ok(pyo3::types::PyList::new(py, &rows)?.into())
            }
            Err(e) => Err(PyErr::new::<pyo3::exceptions::PyRuntimeError, _>(
                e.to_string(),
            )),
        }
    }
}

/// A typed, constructible alternative to the plain dicts `WeatherEnricher`
/// methods return — useful when callers want an object with named
/// attributes (e.g. to build one up field-by-field) rather than a dict
/// literal.
#[pyclass(from_py_object, name = "EnrichedRow")]
#[derive(Clone)]
pub struct PyEnrichedRow {
    #[pyo3(get)]
    pub location: String,
    #[pyo3(get)]
    pub latitude: f64,
    #[pyo3(get)]
    pub longitude: f64,
    #[pyo3(get)]
    pub temperature: f64,
    #[pyo3(get)]
    pub humidity: f64,
    #[pyo3(get)]
    pub condition: String,
    #[pyo3(get)]
    pub timestamp: String,
}

#[pymethods]
impl PyEnrichedRow {
    #[new]
    #[allow(clippy::too_many_arguments)]
    fn new(
        location: String,
        latitude: f64,
        longitude: f64,
        temperature: f64,
        humidity: f64,
        condition: String,
        timestamp: String,
    ) -> Self {
        PyEnrichedRow {
            location,
            latitude,
            longitude,
            temperature,
            humidity,
            condition,
            timestamp,
        }
    }

    fn __repr__(&self) -> String {
        format!(
            "EnrichedRow(location={:?}, latitude={}, longitude={}, temperature={}, humidity={}, condition={:?}, timestamp={:?})",
            self.location, self.latitude, self.longitude, self.temperature, self.humidity, self.condition, self.timestamp
        )
    }
}

#[pyclass(name = "CacheStats")]
pub struct PyCacheStats {
    pub hits: usize,
    pub misses: usize,
    pub proximity_hits: usize,
    pub range_hits: usize,
    pub deduplication_saves: usize,
    pub size: usize,
}

#[pymethods]
impl PyCacheStats {
    fn __repr__(&self) -> String {
        format!(
            "CacheStats(hits={}, misses={}, proximity_hits={}, range_hits={}, dedup_saves={}, size={})",
            self.hits, self.misses, self.proximity_hits, self.range_hits, self.deduplication_saves, self.size
        )
    }

    #[getter]
    fn hit_ratio(&self) -> f64 {
        let total = self.hits + self.misses;
        if total == 0 {
            0.0
        } else {
            self.hits as f64 / total as f64
        }
    }
}

#[pyclass(name = "EnhancedCache")]
pub struct PyEnhancedCache {
    inner: EnhancedCache,
}

#[pymethods]
impl PyEnhancedCache {
    #[new]
    #[pyo3(signature = (cache_size=1000, db_path=None))]
    fn new(cache_size: usize, db_path: Option<String>) -> PyResult<Self> {
        let cache = if let Some(path) = db_path {
            EnhancedCache::with_persistence(cache_size, &path)
                .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))?
        } else {
            EnhancedCache::new(cache_size)
                .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))?
        };
        Ok(PyEnhancedCache { inner: cache })
    }

    fn set_proximity_radius(&mut self, radius_km: f64) {
        self.inner.set_proximity_radius(radius_km);
    }

    fn set_ttl(&mut self, hours: i64) {
        self.inner.set_ttl(hours);
    }

    fn get(
        &self,
        location: String,
        latitude: f64,
        longitude: f64,
        timestamp: String,
        py: Python,
    ) -> PyResult<Option<Py<PyAny>>> {
        match self.inner.get(&location, latitude, longitude, &timestamp) {
            Some(data) => {
                let dict = pyo3::types::PyDict::new(py);
                dict.set_item("location", data.location)?;
                dict.set_item("latitude", data.latitude)?;
                dict.set_item("longitude", data.longitude)?;
                dict.set_item("temperature", data.temperature)?;
                dict.set_item("humidity", data.humidity)?;
                dict.set_item("condition", data.condition)?;
                dict.set_item("timestamp", data.timestamp)?;
                Ok(Some(dict.into()))
            }
            None => Ok(None),
        }
    }

    // One argument per `EnrichedData` field mirrors the Python-facing
    // `get(...)` above and keeps the call site a flat, self-explanatory
    // list of scalars rather than requiring callers to build an
    // intermediate object first.
    #[allow(clippy::too_many_arguments)]
    fn put(
        &self,
        location: String,
        latitude: f64,
        longitude: f64,
        temperature: f64,
        humidity: f64,
        condition: String,
        timestamp: String,
    ) -> PyResult<()> {
        let data = types::EnrichedData {
            location,
            latitude,
            longitude,
            temperature,
            humidity,
            condition,
            timestamp,
        };
        self.inner
            .put(data)
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }

    /// Fetch every cached observation near (`latitude`, `longitude`) whose
    /// timestamp falls within `[start, end]` (RFC3339 timestamps, e.g.
    /// `"2024-06-01T00:00:00Z"`).
    ///
    /// Only the SQLite-backed persistent tier supports range queries, so
    /// this always returns `[]` for a cache constructed without
    /// `db_path=...`.
    fn get_range(
        &self,
        latitude: f64,
        longitude: f64,
        start: String,
        end: String,
        py: Python,
    ) -> PyResult<Vec<Py<PyAny>>> {
        let start_dt = chrono::DateTime::parse_from_rfc3339(&start)
            .map_err(|e| {
                pyo3::exceptions::PyValueError::new_err(format!(
                    "invalid start timestamp {start:?}: {e}"
                ))
            })?
            .with_timezone(&chrono::Utc);
        let end_dt = chrono::DateTime::parse_from_rfc3339(&end)
            .map_err(|e| {
                pyo3::exceptions::PyValueError::new_err(format!(
                    "invalid end timestamp {end:?}: {e}"
                ))
            })?
            .with_timezone(&chrono::Utc);
        let range = DateRange::new(start_dt, end_dt);

        let mut out = Vec::new();
        for data in self.inner.get_range(latitude, longitude, &range) {
            let dict = pyo3::types::PyDict::new(py);
            dict.set_item("location", data.location)?;
            dict.set_item("latitude", data.latitude)?;
            dict.set_item("longitude", data.longitude)?;
            dict.set_item("temperature", data.temperature)?;
            dict.set_item("humidity", data.humidity)?;
            dict.set_item("condition", data.condition)?;
            dict.set_item("timestamp", data.timestamp)?;
            out.push(dict.into_any().unbind());
        }
        Ok(out)
    }

    fn deduplicate_batch(
        &self,
        requests: Vec<(String, f64, f64, String)>,
    ) -> PyResult<(Vec<usize>, usize)> {
        let (missing, hits) = self.inner.deduplicate_batch(&requests);
        Ok((missing, hits))
    }

    fn stats(&self, py: Python) -> PyResult<Py<PyAny>> {
        let s = self.inner.stats();
        let dict = pyo3::types::PyDict::new(py);
        dict.set_item("hits", s.hits)?;
        dict.set_item("misses", s.misses)?;
        dict.set_item("proximity_hits", s.proximity_hits)?;
        dict.set_item("range_hits", s.range_hits)?;
        dict.set_item("deduplication_saves", s.deduplication_saves)?;
        dict.set_item("size", s.size)?;
        let total = s.hits + s.misses;
        let hit_ratio = if total == 0 {
            0.0
        } else {
            s.hits as f64 / total as f64
        };
        dict.set_item("hit_ratio", hit_ratio)?;
        Ok(dict.into())
    }

    fn cleanup_expired(&self) -> PyResult<usize> {
        self.inner
            .cleanup_expired()
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
    }
}
