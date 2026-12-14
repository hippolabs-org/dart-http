# Typed HTTP errors and reusable generated codecs

## Implemented API · 14 December 2026

Extends [shared client operations](client-generation-concept.md).

Enable `typedErrors: true` on `DartHttpClientGenerationOptions` or `DartHttpClientLibrarySpec`. Existing route declarations work as written. Declare reusable constants and compose lists at the route boundary. A route may throw one of its declared code-only constants in the native server runtime. Return `spec.respond(fields)` for JSON payloads. An optional named object schema describes the complete error envelope, including its code.

```dart
const missing = ErrorResponse(status: 404, code: 'RecordingMissing');
const denied = ErrorResponse(status: 403, code: 'FeatureDisabled',
  schema: JsonSchema.object(id: 'FeatureDetails', properties: {
    'code': JsonSchema.string(),
    'feature_id': JsonSchema.string(),
  }, required: ['code', 'feature_id']));
const readErrors = <ErrorResponse>[missing, denied];
```

The generated client uses the existing response object. Each matched error is a subtype of `DartHttpClientError`, retaining headers, status, code, body and lazy access to raw text. A schema-backed error exposes a typed `payload`. Both throwing getters now throw the original HTTP exception, so migrate any catch clauses expecting `StateError` on a failed response.

```dart
switch (response.error) {
  case null:
    return display(response.requireData);
  case RecordingMissingHttpError():
    return requestAnotherRecording();
  case FeatureDisabledHttpError(:final payload):
    return showFeatureDisabled(payload.featureId);
  case final error:
    return handleHttpFailure(error);
}
```

The shared matcher recognizes status and code together. A coded response unknown to the client retains `wireCode`. Only explicitly code-less declarations match a missing discriminator. A coded declaration requires both the status and the exact code. Malformed JSON or typed fields set `malformed`. Failed streams retain at most 1 MiB by default, configurable via `maxStreamErrorBytes`. A truncated error has `truncated == true` and is never partially parsed. Buffered response limits remain a transport concern.

### Exhaustive endpoint switches

Enable `exhaustiveErrors: true` to generate one sealed union for each operation declaring errors. This implies typed errors. The operation name determines the union name. Each generated failure implements every union it participates in. The decoder matches the status and wire code against the operation's declarations. Unknown, truncated and malformed errors become an endpoint-specific unexpected case with the original metadata and bytes.

```dart
return switch (response.error) {
  null => showRecording(response.requireData),
  RecordingMissingHttpError() => requestAnotherRecording(),
  FeatureDisabledHttpError(:final payload) => showFeatureDisabled(payload.featureId),
  UnexpectedLoadRecordingError error => handleHttpFailure(error),
};
```

This example assumes a `loadRecording` operation declaring only the two errors above. Adding another error requires updating the switch. Inferred calls and request handles preserve `DartHttpResponse<Recording, LoadRecordingError>`. Streams preserve `DartHttpStreamedResponse<LoadRecordingError>`. Explicitly widening to the legacy `DartHttpClientResponseObject<Recording>` keeps the same instance and exposes the common `DartHttpClientError?` interface.

### Buffered body codecs

The generator uses constant `JsonBodyEncoder<T>` and `JsonBodyDecoder<T>` instances for JSON. The encoder passes the model's JSON representation to the SDK's `JsonUtf8Encoder`. The decoder fuses UTF-8 and JSON decoding before calling the model factory. Empty bytes still decode as null. Array conversion functions and model encoders are shared within the generated library. Regenerate without the deprecated `directJsonBodyTypes` option. Old generated writers remain compatible with core.

A custom converter implements `HttpBodyEncoder<T>` or `HttpBodyDecoder<T>`. Implement both through `HttpBodyCodec<T>` or use its const factory to pair two converters. Request and success types can differ. The endpoint owns its media types. Converters are shared across calls, so keep request state local.

For example, expose a constant from a client dependency and include that library in the generator's `additionalImports`.

```dart
const exportDecoder = JsonBodyDecoder<Export>(decoder: Export.decode);
```

Select the constant by the route's operation ID. The generated client references it directly. The generated Dart type checker verifies its direction and model type.

```dart
const options = DartHttpClientGenerationOptions(
  exhaustiveErrors: true,
  bodyBindings: {
    'loadExport': DartHttpBodyBinding(decoder: 'exportDecoder'),
  },
);
```

An omitted direction uses the normal converter. A custom converter must produce or consume the endpoint's declared representation. These bindings apply to buffered bodies. Multipart assembly and streaming success delivery keep their existing paths. HTTP errors always use the declared error table and actual response media type. A malformed success still raises `DartHttpDecodingException`.

See the [Protobuf proposal](protobuf-proposal.md) for a possible binary adapter.
