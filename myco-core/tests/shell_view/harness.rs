// Exact production view/link/id/store/extensions. Only unused runtime Offer/identity
// and nearby's service-independent shapes are shims (see README).
extern crate self as myco_napplet_runtime;
pub mod nap {
    pub mod neighbor {
        #[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
        pub struct Offer {
            pub relay_read: bool,
            pub relay_write: bool,
            pub blob_read: bool,
            pub blob_write: bool,
        }
    }
}
pub struct NappletIdentity {
    pub author: String,
    pub d_tag: String,
}
#[path = "../../src/neighbor/id.rs"]
pub mod id;
pub mod nearby {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Reach {
        Radio,
        Local,
    }
    pub fn id() -> super::id::NeighborhoodId {
        super::id::NeighborhoodId::from_name("nearby")
    }
}
#[path = "../../src/neighbor/extensions.rs"]
pub mod extensions;
#[path = "../../src/neighbor/link.rs"]
pub mod link;
#[path = "../../src/neighbor/store.rs"]
pub mod store;
#[path = "../../src/neighbor/view.rs"]
pub mod view;

#[cfg(test)]
#[path = "baseline-view.rs"]
mod baseline_view;

#[cfg(test)]
mod tests;
