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

### JSON byte writers

Shared HTTP operations with static decoders use const endpoint definitions. A library shares one static encoder per input type, nullability and encoding mode, and one error spec per compatible status and code. Specialized byte writers require explicit opt-in via `directJsonBodyTypes`. Only opt in generated schema models whose field accessors and wire representation match the model emitter.

Each request writes into a private growing UTF-8 buffer. The generator emits field access, array loops, null handling, conversions and nested object writes. It resolves referenced schemas from the client registry and preserves conversions for typed IDs and UTC timestamps. Closed empty objects and single required plain string fields keep their small dedicated writers. Open JSON values use recursive map and list encoding with cycle checks. The SDK handles custom objects. Recursive schema edges and external models without explicit opt-in use their existing `toJson()` conversion. Unsupported root shapes use the normal body encoder.
