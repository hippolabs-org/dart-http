## Unreleased

- Require exact status and code for coded errors. Use throwIfError() for mutations. Invalid success payloads throw DartHttpDecodingException. Client invocations report transport failures, cancellation and timeouts separately.
- Expose the endpoint error type through DartHttpResponse and DartHttpStreamedResponse. Preserve the previous response names as general-purpose aliases.
- Add a per-request UTF-8 JSON writer for nested generated objects, arrays and dynamic values.
- Match error status and JSON code in both invocation modes. Retain unknown codes, malformed response diagnostics and bounded streamed failure bytes.
- Failed `requireData` and `requireBodyStream` reads now throw the original `DartHttpClientError` instead of `StateError`.
- Support generated const endpoints, typed error factories, direct JSON byte writers and reusable server error declarations.

## 0.4.3

- `RequestBody.binary` and `RequestBody.binaryStream` accept
  `additionalContentTypes`, which may be exact types or the media ranges
  `type/*` and `*/*`, and a route-specific `maxBytes` that replaces the
  server-wide body limit. `acceptedContentTypes` lists every accepted type.
- Require Dart 3.14.

## 0.4.2

- Require JSON Schema 0.2 and align schema generator dependencies.

## 0.4.1

- Add `GenerateHttpModel` for public schema-derived classes without private
  backing typedefs, with JSON and multipart source support.
- Add immutable endpoint definitions and shared typed JSON, binary, SSE,
  multipart, WebSocket and WebTransport operations. Preserve callable request
  signatures, start handles, metadata, cancellation, timeouts and streaming.

## 0.4.0

- Add `RequestInput.queryAllMap` and `RequestInput.queryParamValues` to read
  every value of a repeated query key in request order (like
  `Uri.queryParametersAll`); `queryMap` keeps last-value semantics.
- Streamed client response bodies now fail with an error instead of ending
  silently when the transport aborts, times out or closes mid-body. Client
  invocation timeouts use a cancellable timer, and a timeout during a streamed
  body ends it with a `TimeoutException`.
- `DartHttpClientResponseObject` and `DartHttpClientError` keep the raw bytes
  and decode `rawBody` lazily on first access; JSON is decoded straight from
  bytes. Constructors stay source compatible (`rawBody` is now optional).
- Generated clients encode JSON request bodies with `JsonUtf8Encoder` straight
  to bytes. Behaviour change: such requests now carry `bodyBytes` instead of a
  `body` string, so transports and tests that read `request.body` must read
  `request.bodyBytes` (UTF-8 JSON); `package:http` transports no longer append
  `charset=utf-8` to a JSON `Content-Type` that lacks it.
- Add `DartHttpClientZeroCopyByteLease`. `DartHttpClientResponse.bodyBytes`
  of a leased body whose lease implements it is the transport's own buffer
  instead of a Dart-heap copy; it owns that storage and stays valid after
  `close()`. Add `DartHttpClientResponse.copyBodyBytes()` for an explicit
  Dart-heap copy.
- **Breaking:** Remove the unused `DartHttpIsolateWorker`,
  `DartHttpIsolateWorkerPool`, and `DartHttpIsolateWorkerPoolStrategy` APIs,
  and drop the `meta` dependency they required.
- **Breaking:** Remove the unused native-code HTTP route handler API:
  `NativeHttpRouteMount`, `NativeHttpRouteDescriptor`,
  `NativeHttpRouteManifest`, `Router.mountNativeHttpRoute` and
  `RouteRegistry.registerNativeHttp`.
- Export `jsonSchemaRouteId`, previously duplicated in the server runtime and
  codegen packages.

## 0.3.64

- Add transport upload measurements and preserve multipart progress without treating source reads as transmitted bytes.

## 0.3.63

- Add provider-neutral JSON/base64 WebSocket extraction rules and single-owner binary payload transfer.

## 0.3.62

- Add `WebSocketKeepAlive` (ping interval and pong timeout, RFC 6455 ping/pong)
  as a per-connection `DartHttpClientWebSocketRequest.keepAlive` and a per-route
  `WebSocketOptions.keepAlive`.

## 0.3.61

- Decode scalar URL query values according to their declared JSON Schema.

## 0.3.60

- Add an ordered native WebSocket byte-stream drain with a trailing binary
  boundary frame.

## 0.3.59

- Add a per-request redirect policy to `DartHttpClientRequest`.

## 0.3.58

- Add an EOF-aware drain-and-flush boundary for native WebSocket byte streams.

## 0.3.57

- Add an optional close-aware WebSocket capability that exposes the peer's
  close code and reason without breaking existing transports.

## 0.3.56

- Add bounded queued base64 text sends and native-owned base64 text stream-pump
  contracts for realtime binary producers.
- Add single-owner request-body leases and lazily materialized response leases.
- Cache owned response bytes so compatibility access does not copy repeatedly.

## 0.3.55

- Add an ownership-consuming base64 text WebSocket send capability with a
  portable Dart fallback.

## 0.3.54

- Add typed `application/x-www-form-urlencoded` request bodies and client encoding.

## 0.3.53

- Return exact native chunk and byte counters from byte-stream boundary fences.

## 0.3.52

- Add `DartHttpClientQueuedWebSocket` for synchronous, bounded ownership
  transfer and ordered outbound flush fences.
- Add session-level Native Exchange byte-stream adoption with native pause,
  resume framing, and ordered boundary fences.

## 0.3.51

- Add ownership-transferring outbound WebSocket binary sends, including a
  reusable prefix for transports that can fragment without copying the leased
  payload in Dart.

## 0.3.50

- Update Native Exchange dependencies to the latest release line.

## 0.3.49

- Add `RequestBody.binary` and `RequestBody.binaryStream` so routes can declare
  buffered or native-streamed raw byte bodies explicitly.

## 0.3.48

- Add explicit response streaming metadata to API contracts. `ResponseSpec.sse()`
  now declares `ResponseStreamingMode.serverSentEvents`.
- Carry generated-client response delivery semantics into the HTTP transport.

## 0.3.47

- Allow request observers to install a concrete `RequestTelemetry`
  implementation before invoking route handlers.

## 0.3.46

- Add a web-safe native request-body marker to the client transport contract.

## 0.3.45

- **Breaking:** Adopt the new Dart HTTP package and public API namespace.
- Add generated-client operation metadata and cancellable request handles.
- Move the FFI-backed `NativeBinaryPayloadLease` implementation to
  the runtime-owned native bridge so the core contract package remains
  web-compilable.
- Remove the now-unused `ffigen` development dependency.

## 0.3.42

- Add long-lived unidirectional and bidirectional stream handles to generated
  WebTransport client sessions.
- Make QUIC protocol stream identifiers optional for browser clients, which do
  not expose them.

## 0.3.41

- Add transport-agnostic contracts for persistent WebTransport
  unidirectional and bidirectional streams.
- Add `BinaryPayloadLease` for single-owner binary transport payloads.
- Add lazy-copy and leased receive/send APIs for WebSocket binary frames and
  WebTransport datagrams and reliable stream payloads.

## 0.3.40

- Add typed single-byte HTTP range parsing and resolution for closed,
  open-ended, and suffix ranges.
- Add standard `206` streaming and `416` response metadata helpers.

## 0.3.39

- Add response content-length parsing and download progress tracking for
  generated-client streamed responses.

## 0.3.38

- Let binary stream responses release pre-acquired resources on every runtime
  exit path.

## 0.3.37

- Add `BinaryStreamResponse` and `ResponseBuilder.binaryStream` for encoded
  response bodies with transport-level backpressure.

## 0.3.36

- Describe `ResponseSpec.binary()` payloads with an OpenAPI-compatible
  `string` schema using the `binary` format.

## 0.3.35

- Require `json_schema` 0.1.2.

## 0.3.34

- Depend on `json_schema` 0.1.1 and remove the legacy JSON Schema and
  `JsonEncodable` re-exports.

## 0.3.33

- Keep HTTP-only model annotations in Dart HTTP as `@FromHttpSchema` and
  `@FromMultipartSchema`.

## 0.3.32

- Add inclusive `minimum` and `maximum` constraints to integer and number JSON
  schemas.

## 0.3.31

- Add `SqlColumnBase` for heterogeneous SQL table column metadata.

## 0.3.30

- Add `SqlKeyManifestEntry` for generated SQL key manifests.

## 0.3.29

- Add `SqlRow` helpers for reading values by typed SQL column projection aliases.

## 0.3.28

- Add reusable API contract endpoint and metadata-only route helpers.

## 0.3.26

- Add `SqlVector` as a shared pgvector value contract.
- Add `SqlDecimal` as a shared lossless decimal value contract.

## 0.3.24

- Add generated-client streamed response contracts for SSE and other long-lived
  HTTP response streams.

## 0.3.22

- Add streamed generated-client request body contracts.
- Add generated-client request timeout contracts that compose with abort
  triggers.
- Stream generated-client multipart form-data uploads without buffering file
  contents into memory.
- Add generated-client multipart upload progress contracts.
- Preserve multipart request content length when every upload file length is
  known.

## 0.3.19

- Add a reusable long-lived isolate request worker for native-backed services.

## 0.3.17

- Add first-class HTTP request observer contracts for route-level
  instrumentation.

## 0.3.16

- Add multipart form-data body contracts and `@FromMultipartSchema`.
- Add schema-backed multipart request body decoder support.
- Add generated-client multipart upload file and byte request body contracts.

## 0.3.13

- Add WebSocket route query schema and query decoder options.

## 0.3.11

- Add WebTransport core route, context, generated-client, datagram, and
  reliable stream payload contracts.

## 0.3.10

- Add binary response contracts with `RawResponse.binary`,
  `ResponseSpec.binary`, generated-client response bytes, and response-builder
  binary helpers.

## 0.3.9

- Add optional database type metadata to SQL column descriptors.

## 0.3.8

- Add route-local decoders for path parameters and query parameters.

## 0.2.0

- Update package constraints for the native HTTP routing and shared core API changes.

## 0.1.0

- Initial internal release.
## 0.3.44

- Add configurable pending-message and pending-byte limits to WebSocket and
  WebTransport route options.
- Expose native binary payload leases from the shared transport layer so
  synchronous consumers can borrow native pointers without runtime coupling.
