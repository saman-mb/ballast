# Hosted model API

Alternative signal source with the same JSON schema as `cuttle/`. A provider credential, when one is needed, belongs in the macOS Keychain under the `ballast` service. It is a model credential, separate from any broker key.

The client that calls the provider will live here in a later phase. It will write signals to the spool and return. It will not submit orders.
