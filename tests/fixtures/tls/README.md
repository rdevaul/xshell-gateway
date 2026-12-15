A certificate authority and a `localhost` server certificate it signed, for
`tests/mattermost.rs` only. The authority's key was discarded; the server's
key is here because the fake server needs it. Nothing trusts these outside
the tests.
