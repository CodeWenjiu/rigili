rigili_macro::mod_prv!(sync, worker);
rigili_macro::mod_flat!(handle, overlay, status);

pub(crate) use sync::{lock, mutate_status};
pub(crate) use worker::WorkerSlots;
