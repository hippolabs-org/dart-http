## 0.4.7

- Answers sent before the request body was read, such as 404, 405 and 413, no
  longer fail with "Connection reset by peer" on the client. The server sends
  the answer at once and discards the rest of the body, up to 8 MiB or 5
  seconds, before it closes the connection.

## 0.4.6

- Use shared media types for body decoding, response writing and OpenAPI.

## 0.4.5

- Serialize declared code-only `ErrorResponse` exceptions from HTTP handlers and retain multiple same-status variants in OpenAPI.

## 0.4.4

- Accept a request whose content type matches any of a body's
  `acceptedContentTypes`, including `type/*` and `*/*` ranges. A 415 response
  lists every accepted type.
- Apply a body's `maxBytes` instead of the `bodyLimit` middleware for that
  route, to buffered and streamed bodies alike. The limit is now checked after
  route matching, so an oversized request to an unknown route gets 404.
- List every accepted content type in the OpenAPI request body.
- Require `dart_http_core` 0.4.3.
- Require Dart 3.14. On Dart 3.13 the leaf FFI call that sends responses fails
  with `NoSuchMethodError`, so the server could not answer requests.

## 0.4.3

- Require JSON Schema 0.2 and align schema generator dependencies.

## 0.4.2

- Convert integer, number, and boolean URL query values according to the
  registered query schema before native validation, including HTTP requests and
  WebSocket handshakes. Resolve scalar schema references and nullable scalar
  types once when compiling routes. Original schema constraints still apply.
- Keep raw query pairs, last-value-wins behavior, and existing `queryDecoder` /
  generated `decodeQuery` callbacks unchanged. JSON bodies, path parameters,
  and headers retain their existing validation behavior.
- Require native artifacts 0.1.37. The native ABI remains 27.

## 0.4.1

- Upgrade Rustls to 0.23.46, rustls-webpki to 0.103.16, Tokio to 1.54.1, and
  jsonschema to 0.60.1, and refresh compatible Rust dependencies with a
  checked-in lockfile.
- Keep WebTransport on Quinn 0.11.12 and quinn-proto 0.11.19, including the
  recent remote crash and memory-exhaustion fixes.
- Require native artifacts 0.1.36. The native ABI remains 27.

## 0.4.0

- Keep repeated request headers (joined with ", ", `Cookie` with "; ") and
  decode header values outside visible ASCII as UTF-8 or ISO-8859-1 instead of
  replacing them with an empty string. Query parameters reach Dart as ordered
  pairs; add `TransportRequest.queryAll` and populate
  `RequestInput.queryAllMap`.
- Answer HEAD requests without their own route from the matching GET route
  (body dropped, `Content-Length` kept), and answer a known path requested
  with an unregistered method with 405 and an `Allow` header instead of 404.
- Release the request context of accepted WebSocket and WebTransport
  handshakes that never open (new `HandshakeAbandoned` transport event 16;
  native ABI 25).
- Harden server lifetime: WebTransport runs as its own task only for servers
  with WebTransport routes and a bind failure no longer stops HTTP, graceful
  shutdown keeps in-flight responses (10 s grace period), and the server is
  registered before it accepts connections.
- An invalid handler-supplied response header now yields 500 instead of an
  empty 200, and handler `Content-Type`/`Content-Length` replace the runtime
  defaults instead of duplicating them.
- A client disconnect during an SSE response removes the pending request and
  cancels the Dart event subscription (native ABI 24).
- Enable only the axum features the runtime uses.
- Use the shared `jsonSchemaRouteId` from `dart_http_core`.
- Dart-produced binary stream and SSE bodies are credit windowed instead of
  stop-and-wait with one 64 KiB chunk in flight: up to
  `listen(streamWindowChunks: 16, streamWindowBytes: 1 MiB)` (configurable)
  may be queued natively ahead of the client, chunks are up to 256 KiB, and
  Dart is woken by one credit event per half window instead of one
  acknowledgement per chunk. Backpressure, the stall timeout (now applied
  while waiting for credit) and disconnect cancellation are unchanged; an
  aborted stream drops queued chunks. Each chunk is copied into Rust once via
  a leaf call. **Breaking (FFI facade):** `DartHttpNative.startSseResponse`
  and `startBinaryStreamResponse` return a `NativeResponseStream` (`write`,
  `finish`, `abort`) instead of `bool`; `startBinaryStreamChunk`,
  `finishSseResponse`, `finishBinaryStreamResponse` and
  `abortBinaryStreamResponse` (and their native exports) are removed, and
  transport event 13 now means "stream credit" with the request id.
- Buffered response bodies are copied from Dart into Rust exactly once:
  `DartHttpNative.tryRespond` passes the `Uint8List`'s address to a leaf
  `dart_http_server_runtime_send_response(…, body, body_length, …)` that
  builds the response `Bytes` directly (previously `Uint8List.fromList`, a
  zero-filled `calloc` copy and a Rust `to_vec`). Byte and text bodies are no
  longer re-copied by the response encoder, and JSON bodies are encoded with
  `JsonUtf8Encoder` straight to bytes instead of `jsonEncode` + `utf8.encode`
  over a normalized copy of the value. `DartHttpNative.webSocketSendBinary`
  uses the same single-copy leaf call. Behaviour change: a non-encodable JSON
  response value now fails with `JsonUnsupportedObjectError` (wrapping the
  previous `StateError`); it still produces a 500 response.
- **Breaking (FFI facade):** transport events reach Dart through a native port
  instead of a `NativeCallable.listener`. `DartHttpNative.startServer` takes
  `eventPort` (a `SendPort.nativePort`) instead of `callback`, the
  `NativeTransportEvent` typedef is gone, and messages are decoded with
  `DartHttpNative.decodeTransportEvent`. Native ABI 27
  (`dartHttpServerRuntimeNativeAbiVersion`; new
  `dart_http_server_runtime_initialize_api_dl`).
- Posting an event no longer takes the global server-state mutex: each server
  owns an `Arc` with its port and a stopped flag, and `Dart_PostInteger` is
  called without any lock held. Pending requests live in a 64-way sharded
  table, and `take_request` builds the native request view outside the lock.
- **Breaking:** Remove the unused `DartHttpNative.sendSseChunk` and its
  `dart_http_server_runtime_send_sse_chunk` export; SSE responses stream
  through the backpressured binary chunk path.
- **Breaking:** Remove native-code HTTP route handler dispatch (`nativeHttp`
  route manifest entries, the `NativeHttpRequest`/`NativeHttpResponse` ABI and
  the internal `dart_http_server_core` Rust crate). Native ABI 26.
- Remove the unused `copyNativeOwnedBytes` helper and the dead job-pool,
  Dart API DL, slice, status, string and owned-bytes helpers from the internal
  `dart_http_core` Rust crate, and fold its remaining byte/pair views into the
  runtime crate.
- Require `dart_http_core` 0.4.0.
- Require native ABI 27 and native artifacts 0.1.35.

## 0.3.55

- Preserve declared binary request bodies without UTF-8 decoding and expose configured response headers through CORS. Native artifacts 0.1.34.

## 0.3.54

- Pin native source builds to Rust 1.99.0, including the macOS 27 library-stripping fix.
- Bump native artifacts to 0.1.33 for the updated toolchain.

## 0.3.53

- Ping clients of WebSocket routes with `WebSocketOptions.keepAlive` and close
  sessions whose client stops answering. Native ABI 23.
- Upgrade the native crate to jsonschema 0.58 and tower-http 0.7, and drop the
  pin on the yanked `time` 0.3.48.

## 0.3.52

- Retain realtime ingress reservations until native payload leases close, respect
  paused Dart listeners, and yield between deliveries. Replace repeated lease
  scans with constant-time release callbacks.
- Await WebSocket writes asynchronously with bounded message/byte admission and
  a configurable 30-second write timeout. Keep reads and close handling independent.
- Bound WebTransport stream admission and pending writes; select compatibility
  payloads or persistent chunks when their consumer subscribes.
- Enforce request body limits before parsing, including streamed/chunked uploads.
  Default to 64 MiB; configure larger uploads with `RustMiddleware.bodyLimit`.
- Validate large buffered bodies on native blocking workers instead of I/O threads.
  Decode large JSON/text/form bodies on bounded Dart workers instead of the request isolate.
- Bump native artifacts to 0.1.31 and native ABI to 22.

## 0.3.51

- Await binary response chunk consumption asynchronously so a paused client cannot
  block the Dart request event loop. Bound each in-flight chunk to 64 KiB.
- Cancel binary producers on disconnect and after a configurable stream stall
  timeout (one minute by default).
- Separate native response reader capacity from I/O workers. Configure it with
  `nativeStreamWorkers` (64 by default); return HTTP 503 when capacity is full.
- Release stalled native readers and cancel queued sends on disconnect.
- Bump native artifacts to 0.1.30 and the native ABI to 21.

## 0.3.50

- Return HTTP 400 for malformed request values rejected during decoding.

## 0.3.49

- Declare Android and iOS Rust targets for source builds under the validated
  Code Assets 2 toolchain.

## 0.3.48

- Upgrade to `hippolabs_native_assets` 0.2.0 for corrected Apple deployment-target propagation and `code_assets` 2.0.

## 0.3.47

- Decode `application/x-www-form-urlencoded` request bodies for typed route handlers.

## 0.3.46

- Retain peer-closed WebSocket sessions until Dart drains every queued frame,
  then release native state after ordered stream termination.
- Apply socket-level backpressure when the bounded Dart ingress queue is full
  instead of closing and discarding an otherwise valid stream.
- Bump the native artifact version to 0.1.28 for the session-release ABI.

## 0.3.45

- Use `hippolabs_native_assets` 0.1.2 so precompiled artifacts are reused from
  Dart's shared hook output instead of copied into build-specific directories.

## 0.3.44

- Update Native Exchange dependencies to the latest release line.
- Bump the native artifact version to 0.1.27.

## 0.3.43

- Add `NativeMultipartFile.copyNativeLease()` to detach uploaded file parts
  into single-owner Native Exchange buffers without a Dart-heap copy.
- Bump the native artifact version to 0.1.26 for the multipart lease ABI.

## 0.3.42

- Preserve bodies declared with `RequestBody.binary` as raw bytes during
  request decoding.
- Deliver bodies declared with `RequestBody.binaryStream` as bounded Native
  Exchange streams without copying payload bytes into the Dart heap.
- Bump the native artifact version to 0.1.25 for the request-stream ABI.

## 0.3.41

- Implement and re-export Native Exchange's generic `NativeByteLease`
  capability for zero-copy WebSocket and WebTransport payload consumers.

## 0.3.40

- Centralize Native Exchange response-stream adoption, cancellation, and buffer
  ownership in `native-exchange-rust`.
- Replace per-chunk blocking-worker scheduling with one bounded reader worker per
  response, preserving backpressure while reducing scheduling overhead.
- Remove the obsolete private HTTP byte-stream ABI.
- Bump the native artifact version to 0.1.24.

## 0.3.39

- Accept shared Native Exchange byte streams in `NativeBinaryStreamResponse`,
  enabling direct native S3-to-HTTP transfer without adapter types or Dart
  body copies.

## 0.3.38

- **Breaking:** Adopt the new Dart HTTP package, native asset, and C ABI
  namespace.
- Use the shared `NativeBinaryPayloadLease` from the runtime-owned native bridge
  instead of exporting an HTTP-specific implementation.
- Internalize the HTTP-specific native bridge types.

## 0.3.37

- Enforce configurable pending-message and pending-byte ceilings for native
  WebSocket and WebTransport ingress queues.
- Close overloaded WebSocket sessions with 1013 and overloaded WebTransport
  sessions with the application overload code instead of accumulating frames.
- Move the native binary payload lease contract into `dart_http_core` for
  synchronous cross-package borrowed-pointer processing.
- Bump the native artifact version to 0.1.20 and require `dart_http_core`
  0.3.44.

## 0.3.36

- Add long-lived unidirectional and bidirectional WebTransport stream handles
  with incremental native-leased receive chunks, flow-controlled writes,
  graceful FIN, reset, stop, stream IDs, and terminal errors.
- Bump the native artifact version to 0.1.19 for the persistent stream ABI.
- Retain native WebSocket and WebTransport message handles as binary payload
  leases instead of eagerly copying their bodies into Dart-managed memory.
- Add borrowed-pointer sends for leased WebSocket binary frames, WebTransport
  datagrams, and WebTransport reliable stream payloads.
- Require `dart_http_core` 0.3.41.

## 0.3.35

- Add `NativeBinaryStreamResponse.partial` for native `206 Partial Content`
  responses with standard range headers and content length.
- Require `dart_http_core` 0.3.40.

## 0.3.34

- Add `NativeBinaryStreamResponse` for native producer-to-HTTP streaming
  without routing body chunks through Dart.
- Bump the native artifact version to 0.1.18 for native stream consumption.

## 0.3.33

- Dispose binary streaming response resources after completion, cancellation,
  failure, and native response startup failure.
- Require `dart_http_core` 0.3.38.

## 0.3.32

- Stream binary response bodies through a backpressured native transport path.
- Require `dart_http_core` 0.3.37.
- Bump the native artifact version to 0.1.17 for the streaming response ABI.

## 0.3.31

- Document binary response media types with an OpenAPI `string/binary` schema.
- Require `dart_http_core` 0.3.36.

## 0.3.30

- Add first-class OpenAPI security schemes and global security requirements.
- Add API-key authentication schemes, tag definitions, external documentation,
  contact and license metadata, and server variables.

## 0.3.29

- Require `json_schema` 0.1.2.

## 0.3.26

- Require `json_schema` 0.1.1 and import JSON Schema contracts directly from
  their owning package.

## 0.3.20

- Add first-class Dart HTTP request observers around route dispatch.
- Require `dart_http_core` 0.3.17.

## 0.3.19

- Decode schema-backed multipart form-data bodies through route-local decoders.
- Expose runtime multipart files through the core `MultipartFile` contract.
- Require `dart_http_core` 0.3.16.

## 0.3.18

- Add final wildcard route segment support for catch-all HTTP routes.
- Bump the native artifact version to 0.1.11 for the route matcher change.
- Bump the native artifact version to 0.1.12 for Rust 1.95 and dependency
  updates.

## 0.3.17

- Decode WebSocket handshake query parameters through route query schemas and
  route-local query decoders.
- Include WebSocket query schema refs in the native route manifest.
- Require `dart_http_core` 0.3.13.

## 0.3.15

- Add WebTransport route runtime support over QUIC/HTTP3 with datagram and
  reliable stream payload handling.
- Require `dart_http_core` 0.3.11.
- Bump the native artifact version to 0.1.10 for the WebTransport ABI.

## 0.3.14

- Send normal HTTP responses through the native runtime as bytes instead of
  UTF-8 strings, enabling true binary responses such as `audio/wav`.
- Require `dart_http_core` 0.3.10.
- Bump the native artifact version to 0.1.7 for the response ABI change.

## 0.3.13

- Decode path parameters and query parameters with route-local decoders before
  falling back to schema-id codecs.
- Require `dart_http_core` 0.3.8.

## 0.3.7

- Bump the native artifact version to 0.1.2 for rebuilt prebuilts.
- Require `dart_http_native_assets` 0.1.2.

## 0.3.5

- Publish Linux arm64 native artifacts.

## 0.3.4

- Use prebuilt Linux and macOS native assets when available, with Rust source
  build fallback.

## 0.3.0

- Declare internal Dart HTTP dependencies with the internal hosted registry.

## 0.2.0

- Update package constraints for the native HTTP routing and shared core API changes.

## 0.1.0

- Initial internal release.
