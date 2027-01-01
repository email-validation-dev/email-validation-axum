# Changelog

## [1.0.3] - 2027-01-01

- Security fixes. Please update to 1.0.3.
- It takes our Rust SDK 1.2.2 from crates.io (`email-validation-sdk`), which was 1.2.1 before.

## [1.0.2] - 2026-12-30

- It takes our Rust SDK 1.2.1 from crates.io (`email-validation-sdk`), which was 1.2.0 before. This crate's code is
  unchanged.

## [1.0.1] - 2026-12-28

- It takes our Rust SDK 1.2.0 from crates.io (`email-validation-sdk`), which was 1.1.0 before.

## [1.0.0] - 2026-12-26

- `CheckedJson<T>` and `CheckedForm<T>` extractors for axum 0.8: check the address before the handler runs, refuse
  only a definite `invalid` by default (HTTP 422), fail open, one request per address.
- `Rejected`, the extractors' rejection, for a handler that answers a refusal its own way.
- `EmailValidation::check` for an address you already have.
