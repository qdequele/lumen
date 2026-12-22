//! Image rescaling counters (ADR 031).

use crate::metrics::Metrics;
use prometheus::{IntCounterVec, Opts};

/// What happened to the images of requests that asked for rescaling. Cheap
/// to clone (the inner counters are `Arc`-backed).
#[derive(Debug, Clone)]
pub struct ImageRescaleMetrics {
    images_total: IntCounterVec,
    bytes_total: IntCounterVec,
}

impl ImageRescaleMetrics {
    fn counters() -> Result<Self, prometheus::Error> {
        Ok(Self {
            images_total: IntCounterVec::new(
                Opts::new(
                    "lumen_image_rescale_total",
                    "Images of requests with rescaling on, by outcome.",
                ),
                &["outcome"],
            )?,
            bytes_total: IntCounterVec::new(
                Opts::new(
                    "lumen_image_rescale_bytes_total",
                    "Bytes of the rescaled images, as received (in) and as sent (out).",
                ),
                &["direction"],
            )?,
        })
    }

    /// Register the counters.
    ///
    /// # Errors
    /// [`prometheus::Error`] if a collector is registered twice.
    pub fn register(metrics: &Metrics) -> Result<Self, prometheus::Error> {
        let m = Self::counters()?;
        let registry = metrics.registry();
        registry.register(Box::new(m.images_total.clone()))?;
        registry.register(Box::new(m.bytes_total.clone()))?;
        Ok(m)
    }

    /// Counters registered nowhere (a second `AppState` on the same
    /// registry); they count but are not exported.
    #[must_use]
    pub fn detached() -> Self {
        // Justified exception to the no-expect rule: the names, help texts
        // and labels are static and valid, so construction cannot fail (the
        // unit test below exercises this exact path).
        #[allow(clippy::expect_used)]
        Self::counters().expect("static metric definitions are valid")
    }

    /// Count one image. `outcome` is one of a fixed set of labels.
    pub fn add_image(&self, outcome: &'static str) {
        self.images_total.with_label_values(&[outcome]).inc();
    }

    /// Count the size of a rescaled image, before and after.
    pub fn add_bytes(&self, received: u64, sent: u64) {
        self.bytes_total.with_label_values(&["in"]).inc_by(received);
        self.bytes_total.with_label_values(&["out"]).inc_by(sent);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_register_once_and_export() {
        let metrics = Metrics::new();
        let m = ImageRescaleMetrics::register(&metrics).unwrap();
        m.add_image("rescaled");
        m.add_bytes(10, 4);
        let text = metrics.encode_text();
        assert!(text.contains(r#"lumen_image_rescale_total{outcome="rescaled"} 1"#));
        assert!(text.contains(r#"lumen_image_rescale_bytes_total{direction="in"} 10"#));
        assert!(text.contains(r#"lumen_image_rescale_bytes_total{direction="out"} 4"#));
        assert!(ImageRescaleMetrics::register(&metrics).is_err());
        ImageRescaleMetrics::detached().add_image("failed");
    }
}
