//! Only unrelated content/link services are stand-ins. The runner copies the
//! complete host, store and id modules verbatim, with real runtime/deck crates.
#![allow(dead_code)]
pub mod neighbor {
    pub mod host;
    pub mod id;
    pub mod store;
    #[async_trait::async_trait]
    impl myco_napplet_runtime::nap::neighbor::NeighborData for host::Neighbors {}
    pub mod nearby {
        pub const NAME: &str = "nearby";
        pub fn id() -> super::id::NeighborhoodId {
            super::id::NeighborhoodId::from_name(NAME)
        }
    }
    pub mod extensions {
        pub const NAPPLET_UPDATES: &str = "napplet-updates";
    }
    pub mod updates {
        pub struct UpdateSink;
        pub struct HeldNapplets;
    }
    pub mod data {
        use std::{path::Path, sync::Arc};
        pub trait EventStores: Send + Sync {}
        #[derive(Default)]
        pub struct MemStores {
            _private: (),
        }
        impl EventStores for MemStores {}
        pub struct Scoped;
        impl Scoped {
            pub fn open(
                _: &Path,
                _: Arc<dyn EventStores>,
                _: Arc<dyn nsite_deck::BlobStore>,
            ) -> Arc<Self> {
                Arc::new(Self)
            }
            pub fn rejoin(&self, _: super::id::NeighborhoodId) {}
            pub async fn leave(&self, _: super::id::NeighborhoodId) {}
        }
    }
    pub mod link {
        use super::id::NeighborhoodId;
        pub struct Shared {
            pub id: NeighborhoodId,
            pub name: String,
        }
        pub struct Links;
        pub struct Link {
            pub id: String,
            pub peer: String,
            pub name: Option<String>,
            pub ephemeral: Option<()>,
        }
        pub struct Reach;
        impl Reach {
            pub fn link_class(&self) -> myco_napplet_runtime::nap::neighbor::LinkClass {
                panic!("link transport is outside this harness")
            }
        }
        impl Links {
            pub fn carrying(&self, _: NeighborhoodId) -> Vec<Link> {
                panic!("link transport is outside this harness")
            }
            pub fn reachable(&self, _: &str) -> bool {
                panic!("outside harness")
            }
            pub fn last_direct(&self, _: &str) -> Option<((), Reach)> {
                panic!("outside harness")
            }
            pub fn set_neighborhoods(&self, _: &str, _: &[Shared], _: &[NeighborhoodId]) {
                panic!("outside harness")
            }
        }
    }
}
