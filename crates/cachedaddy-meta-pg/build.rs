//! Rebuilds the crate when a migration changes: `sqlx::migrate!` embeds `migrations/` at build
//! time, and cargo does not otherwise know the crate reads it.

fn main() {
    println!("cargo:rerun-if-changed=migrations");
}
