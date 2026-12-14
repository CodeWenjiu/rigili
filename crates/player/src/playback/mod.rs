rigili_macro::mod_prv!(sync);
rigili_macro::mod_flat!(handle, status);

pub(crate) use sync::{RenderWake, lock, mutate_status};
