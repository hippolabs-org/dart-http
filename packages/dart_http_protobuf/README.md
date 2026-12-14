# Dart HTTP Protobuf

This optional package binds buffered Dart HTTP requests and successes to messages produced by the official Dart Protobuf generator. It adds no Protobuf dependency to core. JSON endpoints, streaming and file uploads retain their current behavior.

## Declare a binary endpoint

Use a distinct route for the pilot and retain the existing JSON route. The generated `Batch` and `Receipt` factories are imported from the contract's generated message library.

```dart
const batchCodec = ProtobufBodyCodec<Batch>(Batch.fromBuffer);
const receiptCodec = ProtobufBodyCodec<Receipt>(Receipt.fromBuffer);
const exchange = ProtobufEndpoint<Batch, Receipt>(
  input: batchCodec,
  output: receiptCodec,
  maxBytes: 1024 * 1024,
);

app.post('/v1/batch.pb',
  options: RouteOptions(
    operationId: 'submitBatch',
    body: exchange.body,
    success: exchange.success,
    errors: const [ProtobufEndpoint.invalid, ProtobufEndpoint.tooLarge],
  ),
  handler: (ctx) async {
    final batch = exchange.read(ctx.req.bodyOrNull);
    return exchange.respond(await submitBatch(batch));
  },
);
```

Valid empty Protobuf payloads decode to a default instance. Validate presence and business constraints before processing. Use `MappedProtobufCodec<Domain, Batch>` when the public API should retain an existing domain type. Supply a message codec and two conversion functions. Throw `FormatException` for invalid input in the inbound conversion.

## Generate the client

In `DartHttpClientLibrarySpec.fromRouter`, import the library exposing the message types and codec constants through `additionalImports`. Use server codegen 0.6.5 and core 0.4.6 or later.

```dart
const options = DartHttpClientGenerationOptions(
  exhaustiveErrors: true,
  bodyBindings: {
    'submitBatch': DartHttpBodyBinding(
      bodyType: 'Batch',
      encoder: 'batchCodec',
      successType: 'Receipt',
      decoder: 'receiptCodec',
    ),
  },
);
```

The generated client accepts a Batch and returns a typed Receipt. Generated binary success bindings check the response media type before parsing. Non-success responses retain standard JSON error decoding, including the unexpected case for undeclared responses. The server may reject a body at its transport limit before entering a handler, so handle unexpected 413 responses too.

## Generate a .proto contract

Use `generateProtobufSchema` from server codegen with a list of `ProtobufMessageSchema` objects. Each specifies a closed JSON object schema, a permanent property-to-tag map and an optional map of retired names and numbers. Review the emitted .proto alongside contract changes and compile it with `protoc --dart_out=. messages.proto` and the [Dart plugin](https://pub.dev/packages/protoc_plugin). Never derive tags from property order. Moving a field to a different tag is a breaking change even if the new tag is unused.

The emitter supports named references, strings, bools, int64, doubles and lists of these. Dates remain strings. Optional lists use wrappers to preserve the empty-list case. Null and absence share one representation. Open maps, nested arrays and nullable array elements are outside the pilot. Adapters enforce required fields, ranges and other domain constraints. Do not select this mapping for contracts that need a separate explicit null.

## Transport scope

This pilot sends raw `application/protobuf` between controlled native clients and servers. Successes include `X-Content-Type-Options: nosniff`. It has no automatic negotiation or replay. Browser-facing endpoints need a separate decision on Base64 framing and associated limits following the [Protobuf MIME guidance](https://protobuf.dev/reference/protobuf/mime-types/). Measure that overhead before enabling them.
