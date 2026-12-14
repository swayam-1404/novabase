# NovaDB Server Protocol (Phase 14)

NovaDB uses a small binary TCP protocol owned by `nova-server`. A connection can carry multiple request and response pairs in order. Phase 15 advances the protocol to v2 by
adding authentication to the request envelope. Integers are unsigned
big-endian and payload text is UTF-8.

## Frames

Both frames have a 24-byte header: four-byte magic (`NVRQ` for requests,
`NVRS` for responses), `u16` version `2`, one status byte, one reserved zero
byte, `u64` request id, `u32` payload length, and a four-byte
CRC-32/ISO-HDLC checksum. The checksum covers header and payload while treating
its own bytes as zero.

Request status is zero. Its payload starts with a `u32` token byte length and
the UTF-8 bearer token, followed by NovaQL; length `0xffffffff` represents an
explicitly anonymous request. A successful response status
is zero and contains the execution result text. Error responses use stable
codes: protocol `1`, parse `2`, execution `3`, busy `4`, internal `5`,
authentication `6`, authorization `7`, and unknown commit outcome `8`.
Responses copy the trusted request id so clients can correlate work.

## Connection reuse and durable receipts

Clients can send the authenticated request text `:capabilities`. A server that
supports connection reuse returns `persistent-v1`. A parse error indicates an
older server. Each request still authenticates independently. The server returns
one response per request in order. The SDK does not replay a query after a
transport failure.

For an operation that must be safe to retry, the SDK offers
`Client::execute_once(key, query)`. On the wire it sends `:once <NovaId>
<statement>` within the v2 query field. Use a fresh key for each distinct write.
Keep the key and identical query text for retries under the same user. The
persistent backend records the receipt and mutation in the same durable
transaction. A retry after a lost acknowledgement returns the original result.
A reused key for another query or principal is rejected. The receipt catalog
accepts up to one million keys and retains them across checkpoints. Ordinary
unkeyed statements remain supported. Their outcome is unknown if the response
is lost after submission.

## Collection discovery

The exact request text `:collections` is a read-only metadata operation outside
the NovaQL grammar. It uses the same v2 request envelope and requires Read
permission on authenticated servers. A successful response contains one
UTF-8 line per collection, with the identifier and decimal document count
separated by a tab. Each line ends in LF. An empty catalog has an empty
response body. Older servers may return a parse error. Studio retains manual
shortcuts for those connections.

## Resource and lifecycle guarantees

Configuration requires positive connection, timeout and payload limits. The
server uses event-driven accept. It limits admitted sessions and rejects
overload without waiting for the next request. Each frame has a read and write
deadline, including idle time. Durable queries have a work deadline and a
65,536-document materialization limit. The deadline is checked during scans and
before commit. A started disk flush completes without interruption. Responses
are capped at 16 MiB for document and plan output. The durable backend allows
concurrent readers and serializes writers. Independent queued inserts can
share a durable flush. Custom embedded backends still
receive serialized access through the existing interface.

TCP binds to loopback. For remote access place the listener behind an
authenticated encrypted tunnel.

`bind_authenticated` requires a valid session and checks the parsed command's
permission before locking or invoking the backend. Reads require `Read`, CRUD
mutations require `Write`, and collection/index DDL requires `Manage`.
The original `bind` constructor remains an explicitly anonymous embedding mode.
The standalone `nova-server` executable uses `bind_database` with authentication
and persistent storage. See [NovaDB durability](durability.md) for server startup
and checkpoint commands.

Shutdown wakes the listener immediately. Accepted workers finish in-flight
operations and exit before the listener returns. Bad magic,
versions, reserved bytes, lengths, checksums, UTF-8, parser input, and execution
failures become structured responses or typed server errors and never panic.
