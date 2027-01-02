//! The model server: which ones there are and what each model may take
//! (`models`), and how one is asked (`client`).

pub mod client;
pub mod discovery;
pub(crate) mod images;
pub mod models;
mod native;
#[cfg(test)]
mod providers;
mod retry;
mod wire;
