extern crate self as nsite_deck;
pub mod seams {
    include!(concat!(env!("OUT_DIR"), "/seam.rs"));
}
include!(concat!(env!("OUT_DIR"), "/root.rs"));
