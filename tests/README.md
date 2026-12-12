# Schema sanity checks

`check_schemas.py` parses every file in `schemas/` as a Draft 2020-12 JSON Schema and validates the checked-in examples. It also checks that `config/risk.example.yaml` and `config/allowlist.example.yaml` still carry the scaffold ceilings and the liquid pairs.

```sh
python3 -m pip install -r tests/requirements.txt
python3 tests/check_schemas.py
```

`make test` runs this script before `cargo test`.
