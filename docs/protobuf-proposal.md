# Optional Protobuf bodies for HTTP

The [buffered native pilot](../packages/dart_http_protobuf/README.md) implements schema emission, generated client bindings and explicit server helpers. Automatic representation negotiation, browser framing and compatibility checks across schema revisions remain proposed.

**Proposal.** Start with one bounded, structured batch endpoint and a separate JSON route for existing clients. Keep the public Dart method, cancellation, timeout, typed error union and domain result identical. Choose the representation when constructing the client. A failed mutation must never trigger an automatic retry with another encoding.

## Proposed package boundaries

| Owner | Responsibility |
| --- | --- |
| Contract package | Own the versioned message definition, stable field numbers, conversion to domain types and route declarations. |
| Optional `dart_http_protobuf` | Adapt generated messages to `HttpBodyCodec<T>`. Only users of this package take the Protobuf runtime dependency. |
| Core and client generator | Bind request and success converters independently, preserve the declared media type and infer the public model type from contract metadata. |
| Server runtime | Select the route representation, apply byte limits, decode before invoking the typed handler, encode only successful results and retain JSON errors. |

A small adapter can use the generated message factory. This sketch covers message bytes only. Transport framing and validation belong at the HTTP boundary.

```dart
final class ProtobufBodyCodec<T extends GeneratedMessage> implements HttpBodyCodec<T> {
  const ProtobufBodyCodec(this.parse);
  final T Function(List<int>) parse;

  @override
  List<int> encode(T value) => value.writeToBuffer();

  @override
  T decode(Uint8List bytes) => parse(bytes);
}

const batchCodec = ProtobufBodyCodec<Batch>(Batch.fromBuffer);
```

When the application already uses a domain model, bind a converter between it and the generated message. Include both conversions in performance measurements. Avoid generic JSON maps as an intermediate. Reuse an existing .proto where one exists. For a new contract, expose explicit tag metadata in its schema and generate the .proto as a reviewed artifact. Pick one authoritative definition per message.

## Compatibility and transport

1. Keep tag assignments stable across reorders and renames. Reserve removed numbers and names. Reject reused tags and incompatible wire changes in CI. Define presence semantics for absent fields, default values and explicit JSON null before enabling an endpoint. Check unknown enum values, integer ranges and UTC timestamp precision against the existing API.
2. First support one message per buffered HTTP body. Declare the binary representation as `application/protobuf`. The current MIME heuristics do not recognize that type. Use explicit contract metadata for the request encoder, success decoder and server parser. Validate a successful response's actual media type before decoding. Reject unsupported request types with 415 and incompatible Accept values with 406. Document both representations and JSON errors in OpenAPI.
3. Follow the [Protobuf HTTP guidance](https://protobuf.dev/reference/protobuf/mime-types/) on Base64 and `X-Content-Type-Options: nosniff`. Specify the exact transport representation on both ends and measure its overhead. Bound encoded and decoded sizes, nesting and collection counts. Check required domain invariants even after syntactically valid parses. Never log raw messages.
4. Keep error envelopes in JSON. Dispatch non-success statuses before the success codec. Test known errors, unknown codes, unexpected binary failures, malformed successes, empty messages, cancellation and timeouts. Preserve diagnostic metadata without exposing server internals.

## Pilot and decision

Compare an identical structured batch over SDK JSON and Protobuf with one, 100 and 1,000 records. Include a small request as a control. Check domain equality before timing, including old-reader/new-writer and new-reader/old-writer fixtures. Use release builds, alternate execution order and report request and response bytes before and after compression, codec time, allocations, p50/p95 loopback latency, compiled size and generation time. Measure web separately if targeted. Keep arbitrary JSON, uploads and streaming out of the first pilot.

Adopt the binary route only when a measured production bottleneck improves enough to justify the extra schema and dependency. Roll back by selecting the JSON route for future calls. Retain the binary route for supported clients until they migrate.

References include the [Dart generated API](https://protobuf.dev/reference/dart/dart-generated/) and [schema evolution guidance](https://protobuf.dev/best-practices/dos-donts/).
