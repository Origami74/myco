//! Compile and exercise the verbatim production account ownership boundary.
//! Surrounding account services are fixtures; hash/URL policy is not validated.
use super::*;

macro_rules! fixture_debug {
    ($url:ident, $message:literal) => {
        let _ = ($url, format_args!($message));
    };
}
mod tracing {
    pub(crate) use fixture_debug as debug;
}
mod myco_napplet_runtime {
    pub mod nap {
        pub mod resource {
            pub fn validate_https_url(_url: &str) -> Result<(), ()> {
                Ok(())
            }
        }
    }
}

const MAX_AVATAR_BYTES: usize = 8192;
fn blob_hash_in(_url: &str) -> Option<String> {
    None
}
fn sha256_hex(_bytes: &[u8]) -> String {
    unreachable!("hashing is outside this ownership regression")
}
struct Blobs;
impl Blobs {
    async fn get(&self, _sha: &str) -> Result<Option<Vec<u8>>, ()> {
        Ok(None)
    }
    async fn put(&self, _bytes: &[u8]) -> Result<(), ()> {
        Ok(())
    }
}
struct Context {
    blobs: Blobs,
    offline_only: Gate,
    https: Box<dyn HttpsFetcher>,
}
struct Account {
    ctx: Context,
}

include!(concat!(env!("OUT_DIR"), "/account_picture.rs"));

// Take (rather than clone) the body so both Arc::try_unwrap paths are exercised.
struct BodyFetcher(Mutex<Option<Arc<Vec<u8>>>>);
#[async_trait]
impl HttpsFetcher for BodyFetcher {
    async fn get(&self, _url: &str, _max_bytes: usize) -> Result<Arc<Vec<u8>>, HttpsError> {
        Ok(self.0.lock().unwrap().take().unwrap())
    }
}
fn account(body: Arc<Vec<u8>>) -> Account {
    Account {
        ctx: Context {
            blobs: Blobs,
            offline_only: Arc::new(|| false),
            https: Box::new(BodyFetcher(Mutex::new(Some(body)))),
        },
    }
}

#[tokio::test]
async fn unique_picture_body_becomes_owned_without_copying() {
    let body = Arc::new(vec![1, 2, 3]);
    let original = body.as_ptr();
    let owned: Vec<u8> = account(body)
        .load_picture("https://example.test/avatar")
        .await
        .unwrap();
    assert_eq!(owned, [1, 2, 3]);
    assert_eq!(owned.as_ptr(), original);
}

#[tokio::test]
async fn shared_picture_body_becomes_independent_owned_bytes() {
    let body = Arc::new(vec![4, 5, 6]);
    let mut owned: Vec<u8> = account(body.clone())
        .load_picture("https://example.test/avatar")
        .await
        .unwrap();
    assert_eq!(owned, *body);
    assert_ne!(owned.as_ptr(), body.as_ptr());
    owned[0] = 9;
    assert_eq!(body.as_slice(), &[4, 5, 6]);
}
