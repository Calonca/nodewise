# Debugging and time

- Slow on purpose? Add `exception slow: <reason> fingerprint <hex>`. The failure message gives the
  fingerprint. The exception lapses when the node changes and fails once nothing needs it.
- Debugging: `nodewise debug <node>` prints every call (inputs, output, µs) while the checks run.
  `nodewise time <node>` gives the time per callee. `nodewise isolate <node>` runs the node's checks against
  stand-ins of what it calls. None of these write into your files.
