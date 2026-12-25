## Summary

<!-- Briefly describe what this PR changes and why. -->

## Related Issues

<!-- Link related issues, e.g. Closes #123 -->

## Type of Change

- [ ] Bug fix
- [ ] New feature
- [ ] Documentation / packaging / CI
- [ ] Refactor or performance improvement
- [ ] Security hardening

## Verification

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy --all-targets -- -D warnings`
- [ ] `cargo test`
- [ ] `cargo test -p mchub-web --lib`
- [ ] `cargo clippy -p mchub-web --target wasm32-unknown-unknown --all-targets -- -D warnings`

## Checklist

- [ ] No secrets, tokens, real hostnames, or personal data included
- [ ] UI changes follow AetherFlow UI v2 rules (dark/light parity, flat surfaces, strict CSP, no inline `style="..."`)
- [ ] Documentation updated (`README.md`, `docs/OPERATIONS.md`, `ARCHITECTURE.md`, `.env.example`, `CHANGELOG.md`) if routes, behavior, or env vars changed
