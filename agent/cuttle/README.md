# cuttle

Local signal source. A future `cuttle` process on the Mac will write `schemas/signal.schema.json` documents into a spool directory. This directory is the placeholder for that process: prompt files, a run command, and a spool writer.

Keep prompt text qualitative. Put position size, exposure, drawdown, and the ticker allowlist in the engine, where `assess` and `validate_signal` already enforce them. The local process does not receive broker keys.
