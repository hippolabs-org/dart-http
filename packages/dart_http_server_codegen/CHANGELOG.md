## 0.6.12

- Generate typed super parameters in server result success constructors to satisfy `use_super_parameters` while preserving the endpoint success type.

## 0.6.11

- Generate exhaustive client errors and endpoint-specific server results by default for operations with declared errors. Set `exhaustiveErrors: false` for legacy output.
- Write buffered server results to `server.results.g.dart` or the file supplied as `serverResultsFile`. Constructors accept the success type or the fields of a declared error. The contract supplies the error status and code.

## 0.6.10

- Use the shared multipart encoder for generated upload classes. Enable `useSharedMultipartEncoder` for imported classes implementing `MultipartEncodable`.

## 0.6.9

- Use `JsonListBodyDecoder<T>` from dart_http_core 0.4.9 for lists of JSON models and maps. Keep specialized decoding for nullable items and nested arrays.

## 0.6.8

- Add opt-in `useDefaultJsonEncoder` to omit per-model JSON request callbacks while retaining const endpoints. Multipart, raw and custom encoders retain their existing handling.

## 0.6.7

- Share identical ordered error lists and emit compact operation getters and unexpected variants. Regenerate with core 0.4.8. Uppercase codes such as AGENT_NOT_FOUND now generate AgentNotFoundHttpError. Wire values stay unchanged.

## 0.6.6

- Use shared media type matching for generated client codecs and streams.

## 0.6.5

- Bind typed binary inputs and outputs by operation ID and generate Protobuf message schemas from tagged JSON contracts.

## 0.6.4

- Generate reusable JSON body converters for buffered calls. Select custom encoder and decoder constants by operation ID with `bodyBindings`.
- Deprecate `directJsonBodyTypes`. Regeneration now uses the standard JSON representation. Existing clients can keep running against the new core.

## 0.6.3

- Type response.error directly for exhaustive operations, including request handles and streams. Remove the intermediate union factory.
- Generate sealed endpoint error unions with exhaustiveErrors, emit nested request writers for opted-in models and discover model dependencies through arrays.
- Add `typedErrors` and `directJsonBodyTypes` options for shared static encoders, const HTTP endpoints, reusable typed error factories and selected direct JSON writers. See the [client design](../../docs/typed-http-errors.md).

## 0.6.2

- Require build 5 and build_runner 2.17 to support current builders.

## 0.6.1

- Require `json_schema` 0.2 and preserve null schemas and discriminators in
  generated HTTP model schema constants.
- Read inherited schema fields so composite branches survive code generation.

## 0.6.0

- Generate public classes directly from `@GenerateHttpModel` schema constants.
  Existing typedef annotations and generic model declarations remain supported.
- Preserve const construction and public alias names when a field still uses a
  legacy typedef of a private class, without suppressing public-API diagnostics.
- **Breaking:** Generated clients reuse typed core operations by default instead
  of emitting an endpoint-specific public class for every method. Normal calls,
  `.start`, `.info` and binary `.stream` keep their signatures. Set
  `useSharedOperations: false` to retain legacy operation types and constructors.
- Keep endpoint-specific output for uncommon argument signatures. Share stable
  metadata/codecs between invocations and preserve multipart upload progress.
- Use the same JSON object model emitter for contract and client models, while
  retaining distinct inbound multipart and outbound upload models.
- Emit required named parameters first and sorted directives. Exempt generated
  code only from the optional dot-shorthand style diagnostic.
- Preserve public typedef identities in generated constructors when their backing
  types are private.
- Require `dart_http_core` 0.4.1.

## 0.5.0

- **Breaking:** Require `dart_http_core` 0.4.0.
- Fix generated client models for nullable array items: decode them with a
  null check and encode them as nullable.
- Behaviour change: encode date-time fields as UTC
  (`toUtc().toIso8601String()`) in generated clients and `@FromHttpSchema`
  models, so local `DateTime` values keep their instant.
- Use the shared `jsonSchemaRouteId` from `dart_http_core`.
- Require `analyzer` 14.5 and `source_gen` 4.3.
- Stop generating client operations for native HTTP route mounts, which were
  removed from `dart_http_core`.

## 0.4.3

- Generate `decodeQuery` for schema-backed models with scalar query fields.
- Require `dart_http_core` 0.3.61 for schema-aware query conversion.

## 0.4.2

- Decode top-level JSON arrays item by item in generated clients, including
  arrays of external schema model types.
- Omit the JSON Schema import when a generated client has no local models.

## 0.4.1

- Generate explicit server-sent event delivery semantics from
  `ResponseSpec.sse()` contracts.
- Require `dart_http_core` 0.3.48.

## 0.4.0

- **Breaking:** Adopt the new Dart HTTP package, builder, and generated API
  namespace.
- **Breaking:** Generate callable HTTP operation objects with `info`, `call`,
  and `start`, plus WebSocket and WebTransport operation objects with `info`
  and `connect`.
- Move binary streaming from an operation-name `Stream` suffix to the generated
  operation object's `stream` method.

## 0.3.41

- Generate an additive streamed-response method alongside each buffered
  `Uint8List` client method.
- Require `dart_http_core` 0.3.39.

## 0.3.40

- Infer `Uint8List` for client operation schemas using the JSON Schema
  `binary` string format.
- Require `dart_http_core` 0.3.36.

## 0.3.39

- Require `json_schema` 0.1.2.

## 0.3.38

- Require `json_schema` 0.1.1 and import JSON contracts directly in generated
  clients and models.

## 0.3.37

- Support `@FromHttpSchema` for generated Dart HTTP request and response
  models, keeping HTTP status metadata out of portable `@FromSchema`.
- Reserve `@FromSchema` model generation for the standalone `json_schema_gen`
  builder.

## 0.3.36

- Preserve JSON Schema `minimum` and `maximum` constraints in generated model
  schemas.
- Require `dart_http_core` 0.3.32.

## 0.3.33

- Apply configured builder formatter options to the final generated shared part
  output.
- Support formatter options for generated client libraries, bindings, models,
  and file emission.

## 0.3.30

- Generate streamed client methods for `ResponseSpec.sse()` routes.
- Require `dart_http_core` 0.3.23.

## 0.3.27

- Generate optional multipart upload progress callbacks for multipart client
  routes.
- Generate optional request timeout parameters for HTTP client routes.
- Require `dart_http_core` 0.3.22.

## 0.3.24

- Generate typed multipart form-data body models from `@FromMultipartSchema`.
- Generate multipart client body DTOs with `MultipartUploadFile` fields and
  `toMultipartFormData()` encoders.
- Map `string(format: binary)` multipart fields to `MultipartFile`.
- Require `dart_http_core` 0.3.16.

## 0.3.20

- Generate WebSocket client query parameters from `WebSocketOptions.query`.
- Discover WebSocket query schemas from router registries for generated client
  models.
- Require `dart_http_core` 0.3.13.

## 0.3.18

- Generate WebTransport client connection methods and support sessions with
  datagrams and reliable stream payloads.
- Require `dart_http_core` 0.3.11.

## 0.3.17

- Generate `Uint8List` client bindings for binary response contracts.
- Require `dart_http_core` 0.3.10.

## 0.3.16

- Preserve route-local path parameter and query parameter decoders when
  deriving effective route options.
- Require `dart_http_core` 0.3.8.

## 0.3.8

- Update `dart_http_server_runtime` constraint for rebuilt native artifacts.

## 0.3.7

- Update `dart_http_server_runtime` constraint for Linux arm64 native
  artifacts.

## 0.3.6

- Update `dart_http_server_runtime` constraint for prebuilt native asset
  support.

## 0.3.0

- Declare internal Dart HTTP dependencies with the internal hosted registry.

## 0.2.0

- Update package constraints for the native HTTP routing and shared core API changes.

## 0.1.0

- Initial internal release.
