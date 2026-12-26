use async_trait::async_trait;

use crate::val::Val;

#[async_trait]
pub trait EmbeddingProvider: Send + Sync {
    /// Generate a single embedding vector for the given text.
    async fn embed(&self, text: &str) -> Result<Vec<f32>, String>;

    /// Batch-embed multiple texts for efficiency.
    async fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, String>;

    /// Dimensionality of the vectors produced by this provider.
    fn dimensions(&self) -> u32;

    /// Model identifier (e.g. "bge-base-en-v1.5").
    fn model_name(&self) -> &str;

    /// Ensure the model is downloaded and ready. Idempotent.
    async fn ensure_ready(&self) -> Result<(), String>;

    fn provider_type(&self) -> &str;
}

// ---------------------------------------------------------------------------
// Local embedding provider (fastembed / ONNX)
// ---------------------------------------------------------------------------

#[cfg(feature = "local-embeddings")]
pub mod local {
    use super::*;
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::sync::{Arc, LazyLock, Mutex, OnceLock};
    use tokio::sync::OnceCell;

    /// Dedicated CPU thread pool for local (FastEmbed/ONNX) embedding work.
    ///
    /// Local embedding host functions are invoked from the VM, which already runs
    /// on a Tokio `spawn_blocking` thread and bridges to async via `block_on`.
    /// Running the CPU-bound embed/init work via `spawn_blocking` from there nests
    /// blocking-pool usage: the parked VM thread holds one blocking-pool slot while
    /// the embed task needs another. Under load this can exhaust Tokio's blocking
    /// pool (every slot a VM thread parked on `block_on`, with no slot left to run
    /// the embed task) and deadlock. Routing embed work to threads outside the
    /// blocking pool removes that coupling. Model access is already serialized by a
    /// `Mutex`, so a small pool is plenty.
    type EmbedJob = Box<dyn FnOnce() + Send + 'static>;

    struct EmbedExecutor {
        tx: mpsc::Sender<EmbedJob>,
    }

    impl EmbedExecutor {
        fn new() -> Self {
            let (tx, rx) = mpsc::channel::<EmbedJob>();
            let rx = Arc::new(Mutex::new(rx));
            let threads = std::thread::available_parallelism()
                .map(|v| v.get())
                .unwrap_or(2)
                .clamp(1, 4);
            for i in 0..threads {
                let rx = Arc::clone(&rx);
                std::thread::Builder::new()
                    .name(format!("hot-embed-{i}"))
                    .spawn(move || {
                        loop {
                            // Hold the lock only to dequeue, never while running.
                            let job = {
                                let guard = match rx.lock() {
                                    Ok(g) => g,
                                    Err(_) => break,
                                };
                                guard.recv()
                            };
                            match job {
                                Ok(job) => {
                                    // Isolate job panics so a single bad embed
                                    // call cannot permanently shrink the pool.
                                    let _ =
                                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                                }
                                Err(_) => break, // all senders dropped
                            }
                        }
                    })
                    .expect("failed to spawn hot-embed worker thread");
            }
            Self { tx }
        }

        async fn run<F, T>(&self, f: F) -> Result<T, String>
        where
            F: FnOnce() -> T + Send + 'static,
            T: Send + 'static,
        {
            let (res_tx, res_rx) = tokio::sync::oneshot::channel();
            self.tx
                .send(Box::new(move || {
                    let _ = res_tx.send(f());
                }))
                .map_err(|_| "local embedding executor stopped".to_string())?;
            res_rx
                .await
                .map_err(|_| "local embedding executor dropped job".to_string())
        }
    }

    fn embed_executor() -> &'static EmbedExecutor {
        static EXECUTOR: OnceLock<EmbedExecutor> = OnceLock::new();
        EXECUTOR.get_or_init(EmbedExecutor::new)
    }

    /// Run `work` on an embedding thread, with the model to itself. The process
    /// shares the model, so a call that panicked must not fail the ones after it.
    async fn run_with_model<M, T>(
        model: Arc<Mutex<M>>,
        work: impl FnOnce(&mut M) -> T + Send + 'static,
    ) -> Result<T, String>
    where
        M: Send + 'static,
        T: Send + 'static,
    {
        embed_executor()
            .run(move || {
                let mut model = model.lock().unwrap_or_else(|e| e.into_inner());
                work(&mut model)
            })
            .await
    }

    type SharedModel = Arc<OnceCell<Arc<Mutex<fastembed::TextEmbedding>>>>;

    /// The process's one copy of a model, loaded by whichever provider first
    /// needs it. Loading reads hundreds of megabytes, and callers such as the
    /// app's store search make a provider per request.
    fn shared_model(model_name: &str, cache_dir: &str) -> SharedModel {
        static MODELS: LazyLock<Mutex<HashMap<(String, String), SharedModel>>> =
            LazyLock::new(Mutex::default);
        MODELS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry((model_name.to_string(), cache_dir.to_string()))
            .or_default()
            .clone()
    }

    pub struct LocalEmbeddingProvider {
        model_name: String,
        cache_dir: PathBuf,
        model: SharedModel,
    }

    impl LocalEmbeddingProvider {
        pub fn new(model_name: &str, cache_dir: &str) -> Self {
            Self {
                model_name: model_name.to_string(),
                cache_dir: PathBuf::from(cache_dir),
                model: shared_model(model_name, cache_dir),
            }
        }

        async fn get_model(&self) -> Result<Arc<Mutex<fastembed::TextEmbedding>>, String> {
            self.model
                .get_or_try_init(|| async {
                    let model_name = self.model_name.clone();
                    let cache_dir = self.cache_dir.clone();

                    embed_executor().run(move || {
                        let model_type = match model_name.as_str() {
                            "bge-small-en-v1.5" => {
                                fastembed::EmbeddingModel::BGESmallENV15
                            }
                            "bge-base-en-v1.5" | "" => {
                                fastembed::EmbeddingModel::BGEBaseENV15
                            }
                            "bge-large-en-v1.5" => {
                                fastembed::EmbeddingModel::BGELargeENV15
                            }
                            other => {
                                return Err(format!(
                                    "Unknown local embedding model: {other}. \
                                     Supported: bge-small-en-v1.5, bge-base-en-v1.5, bge-large-en-v1.5"
                                ));
                            }
                        };

                        std::fs::create_dir_all(&cache_dir).map_err(|e| {
                            format!("Failed to create model cache dir: {e}")
                        })?;

                        let init = fastembed::TextInitOptions::new(model_type)
                            .with_cache_dir(cache_dir)
                            .with_show_download_progress(true);

                        let model = fastembed::TextEmbedding::try_new(init)
                            .map_err(|e| format!("Failed to load embedding model: {e}"))?;

                        Ok(Arc::new(Mutex::new(model)))
                    })
                    .await
                    .map_err(|e| format!("Embedding model init task failed: {e}"))?
                })
                .await
                .cloned()
        }
    }

    #[async_trait]
    impl EmbeddingProvider for LocalEmbeddingProvider {
        async fn embed(&self, text: &str) -> Result<Vec<f32>, String> {
            let model = self.get_model().await?;
            let text = text.to_string();
            run_with_model(model, move |model| {
                let results = model
                    .embed(vec![text], None)
                    .map_err(|e| format!("Embedding failed: {e}"))?;
                results
                    .into_iter()
                    .next()
                    .ok_or_else(|| "No embedding returned".to_string())
            })
            .await
            .map_err(|e| format!("Embedding task failed: {e}"))?
        }

        async fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, String> {
            let model = self.get_model().await?;
            let texts: Vec<String> = texts.iter().map(|s| s.to_string()).collect();
            run_with_model(model, move |model| {
                model
                    .embed(texts, None)
                    .map_err(|e| format!("Batch embedding failed: {e}"))
            })
            .await
            .map_err(|e| format!("Batch embedding task failed: {e}"))?
        }

        fn dimensions(&self) -> u32 {
            match self.model_name.as_str() {
                "bge-small-en-v1.5" => 384,
                "bge-base-en-v1.5" | "" => 768,
                "bge-large-en-v1.5" => 1024,
                _ => 768,
            }
        }

        fn model_name(&self) -> &str {
            &self.model_name
        }

        async fn ensure_ready(&self) -> Result<(), String> {
            let _ = self.get_model().await?;
            Ok(())
        }

        fn provider_type(&self) -> &str {
            "local"
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const TEST_MODEL_NAME: &str = "bge-small-en-v1.5";
        const TEST_MODEL_DIMENSIONS: usize = 384;

        static TEST_LOCK: LazyLock<tokio::sync::Mutex<()>> =
            LazyLock::new(|| tokio::sync::Mutex::new(()));

        fn test_cache_dir() -> String {
            std::env::var("HOT_LOCAL_EMBEDDING_TEST_CACHE").unwrap_or_else(|_| {
                std::env::temp_dir()
                    .join("hot-local-embedding-tests")
                    .to_string_lossy()
                    .into_owned()
            })
        }

        fn test_provider() -> LocalEmbeddingProvider {
            LocalEmbeddingProvider::new(TEST_MODEL_NAME, &test_cache_dir())
        }

        fn assert_embedding_shape(embedding: &[f32]) {
            assert_eq!(embedding.len(), TEST_MODEL_DIMENSIONS);
            assert!(
                embedding.iter().all(|value| value.is_finite()),
                "embedding contained a non-finite value"
            );
        }

        #[test]
        fn providers_of_one_model_share_its_loaded_copy() {
            let provider = |model, dir| LocalEmbeddingProvider::new(model, dir).model;
            let first = provider("bge-small-en-v1.5", "shared-model-test");
            let again = provider("bge-small-en-v1.5", "shared-model-test");
            assert!(Arc::ptr_eq(&first, &again));
            let other_model = provider("bge-base-en-v1.5", "shared-model-test");
            assert!(!Arc::ptr_eq(&first, &other_model));
            let other_dir = provider("bge-small-en-v1.5", "shared-model-test-2");
            assert!(!Arc::ptr_eq(&first, &other_dir));
        }

        #[tokio::test]
        async fn a_panicked_embedding_does_not_fail_the_next_one() {
            let model = Arc::new(Mutex::new(1));
            let panicked =
                run_with_model(model.clone(), |_: &mut i32| -> i32 { panic!("bad input") }).await;
            assert!(panicked.is_err());
            assert!(model.is_poisoned());
            let next = run_with_model(model, |model| *model + 1).await;
            assert_eq!(next, Ok(2));
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[ignore = "downloads and initializes a FastEmbed ONNX model"]
        async fn local_embedding_provider_embeds_single_and_batch() {
            let _guard = TEST_LOCK.lock().await;
            let provider = test_provider();

            assert_eq!(provider.provider_type(), "local");
            assert_eq!(provider.model_name(), TEST_MODEL_NAME);
            assert_eq!(provider.dimensions(), TEST_MODEL_DIMENSIONS as u32);

            provider.ensure_ready().await.unwrap();

            let single = provider
                .embed("hot local embedding smoke test")
                .await
                .unwrap();
            assert_embedding_shape(&single);

            let batch = provider
                .embed_batch(&[
                    "hot local embedding batch test one",
                    "hot local embedding batch test two",
                ])
                .await
                .unwrap();
            assert_eq!(batch.len(), 2);
            for embedding in batch {
                assert_embedding_shape(&embedding);
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        #[ignore = "downloads and initializes a FastEmbed ONNX model"]
        async fn local_embedding_provider_handles_concurrent_embeds() {
            let _guard = TEST_LOCK.lock().await;
            let provider = Arc::new(test_provider());
            provider.ensure_ready().await.unwrap();

            let handles = (0..4)
                .map(|idx| {
                    let provider = Arc::clone(&provider);
                    tokio::spawn(async move {
                        let text = format!("hot local embedding concurrent test {idx}");
                        provider.embed(&text).await
                    })
                })
                .collect::<Vec<_>>();

            for handle in handles {
                let embedding = handle.await.unwrap().unwrap();
                assert_embedding_shape(&embedding);
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[ignore = "downloads and initializes a FastEmbed ONNX model"]
        async fn local_embedding_matches_reference_values() {
            // Produced with fastembed 5.17 and unchanged in 7.1 and 7.8 (fancy-regex).
            // Stored vectors only stay comparable while these hold.
            const REFERENCE_PREFIX: [f32; 8] = [
                -0.020829, -0.005926, 0.007389, -0.015848, 0.025874, 0.009380, -0.000085, -0.010167,
            ];
            let _guard = TEST_LOCK.lock().await;
            let embedding = test_provider()
                .embed("hot local embedding reference one")
                .await
                .unwrap();
            assert_embedding_shape(&embedding);
            for (index, (actual, expected)) in embedding.iter().zip(REFERENCE_PREFIX).enumerate() {
                assert!(
                    (actual - expected).abs() < 1e-4,
                    "dimension {index}: {actual} != {expected}"
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Factory
// ---------------------------------------------------------------------------

pub fn embedding_provider_from_config(conf: &Val) -> Option<Box<dyn EmbeddingProvider>> {
    let provider_str = conf
        .get("store.embedding.provider")
        .and_then(|v| match v {
            Val::Str(s) => Some(s.to_string()),
            _ => None,
        })
        .unwrap_or_else(|| "local".to_string());

    let _model = conf
        .get("store.embedding.model")
        .and_then(|v| match v {
            Val::Str(s) => Some(s.to_string()),
            _ => None,
        })
        .unwrap_or_else(|| "bge-base-en-v1.5".to_string());

    let _cache_dir = conf
        .get("store.models.path")
        .and_then(|v| match v {
            Val::Str(s) => Some(s.to_string()),
            _ => None,
        })
        .unwrap_or_else(|| ".hot/models".to_string());

    match provider_str.as_str() {
        #[cfg(feature = "local-embeddings")]
        "local" => Some(Box::new(local::LocalEmbeddingProvider::new(
            &_model,
            &_cache_dir,
        ))),
        #[cfg(not(feature = "local-embeddings"))]
        "local" => {
            tracing::warn!(
                "Local embeddings requested but 'local-embeddings' feature is not enabled. \
                 Embeddings will not be available."
            );
            None
        }
        other => {
            tracing::warn!(
                "Unknown embedding provider '{other}'. Embeddings will not be available."
            );
            None
        }
    }
}
