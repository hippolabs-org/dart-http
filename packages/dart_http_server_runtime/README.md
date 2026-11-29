# dart_http_server_runtime

Concrete HTTP runtime package for Dart HTTP.

Use this package directly when you want the low-level Dart HTTP API surface
without the higher-level HTTP server package. It re-exports the shared
contracts from `dart_http_core`, but owns the concrete native server bridge,
route compilation, middleware configuration, and runtime request dispatch.

## Quick Start

```dart
import 'package:dart_http_server_runtime/dart_http_server_runtime.dart';

Future<void> main() async {
  final app = DartHttp<AppServices>(
    services: AppServices.new,
    openApiDocument: OpenApiDocument(
      title: 'Example API',
      version: '1.0.0',
    ),
  );

  app.get('/health', handler: (ctx) => const {'status': 'ok'});
  await app.listen(host: '0.0.0.0', port: 8080);
}

final class AppServices {
  const AppServices();
}
```

## Query schema validation

Reference an installed query schema in `RouteOptions.query`. Native validation
converts URL strings to the declared integer, number, or boolean type before
checking that schema. Numeric bounds, enums, required properties, and unknown
property rules continue to apply. Strings such as the ID `00042` stay strings.

Existing generated model decoders stay the same:

```dart
RouteOptions(
  query: ListQuery.schemaRef,
  queryDecoder: ListQuery.decodeQuery,
);
```

The conversion is used only for native validation. `queryDecoder`, `queryMap`,
and `queryAllMap` still receive raw strings; `decodeQuery` constructs the typed
Dart model. Missing properties stay absent so model decoders can apply their
defaults. Repeated scalar keys use the last value for validation, matching
`queryMap`, while `queryAllMap` preserves every value.

Query type information is compiled once per route, including local component
references, aliases, and unambiguous nullable scalar types. Invalid scalar values
remain subject to the original schema and return `422`. Ambiguous unions and
structured values receive no inferred encoding and retain string validation.
The same conversion applies to WebSocket handshake query validation. JSON body,
path parameter, and header validation are unchanged.

## OpenAPI Security

Declare named security schemes and global requirements on `OpenApiDocument`:

```dart
final app = DartHttp<AppServices>(
  services: AppServices.new,
  openApiDocument: OpenApiDocument(
    contact: const OpenApiContact(email: 'api@example.com'),
    license: const OpenApiLicense(name: 'MIT', identifier: 'MIT'),
    servers: const [
      OpenApiServer(
        url: 'https://api.example.com/{version}',
        variables: {
          'version': OpenApiServerVariable(
            defaultValue: 'v1',
            enumValues: ['v1', 'v2'],
          ),
        },
      ),
    ],
    tags: const [
      OpenApiTag(name: 'users', description: 'User operations.'),
    ],
    externalDocs: const OpenApiExternalDocumentation(
      url: 'https://docs.example.com',
    ),
    securitySchemes: const {
      'BearerAuth': OpenApiSecurityScheme.http(scheme: 'bearer'),
      'ApiKeyAuth': OpenApiSecurityScheme.apiKey(
        name: 'X-API-Key',
        in_: OpenApiApiKeyLocation.header,
      ),
    },
    security: [OpenApiSecurityRequirement.scheme('BearerAuth')],
  ),
);
```

This emits `components.securitySchemes.BearerAuth` and a global
`security: [{BearerAuth: []}]` requirement in the OpenAPI document.

For local-only development, omit `host:` and the runtime stays bound to
`127.0.0.1`. For deployment, pass a real bind address such as `0.0.0.0` or
`::`.

## Key Building Blocks

- `DartHttp` starts the native server and dispatches requests to registered
  routes
- `Router.get`, `post`, `put`, `patch`, `delete`, `head`, and `options` add
  inline HTTP handlers without writing a route class, with metadata grouped in
  `RouteOptions`
- `HttpRouteDefinition` is the main HTTP route base class from `dart_http_core`
- `RouteOptions`, `RequestBody`, `ResponseSpec`, and `ResponseSet` describe the
  request and response shape in `dart_http_core`
- `RequestContext` gives handlers access to services, decoded request values, and
  request-scoped extensions through `dart_http_core`
- `WebSocketContext` gives WebSocket handlers typed text, JSON, binary, and
  mixed-frame streams plus matching send helpers
- `JsonSchema`, including `JsonSchema.ref`, and `JsonSchemaRegistry` connect the
  runtime to generated JSON Schema metadata through `dart_http_core`
- `RustMiddleware` configures the transport-layer middleware stack

## Request Body Ergonomics

Handlers should use `ctx.req` for both decoded Dart payloads and native body
access:

```dart
app.post('/upload', handler: (ctx) async {
  final rawBody = ctx.req.nativeBody;
  final bytes = rawBody?.copyBytes();

  final form = await ctx.req.multipart();
  final file = form.files.single;
  return {'bytes': bytes?.length ?? file.length};
});
```

`nativeBody` is a borrowed view and is only valid while the current request is
being handled. Copy bytes if data needs to outlive the handler.

For large request bodies consumed by another native component, declare a
native stream instead:

```dart
app.patch(
  '/upload',
  options: const RouteOptions(
    body: RequestBody.binaryStream(contentType: 'application/partial-upload'),
  ),
  handler: (ctx) async {
    final incoming = ctx.req.nativeBodyStream!;
    await nativeStorage.write(incoming.takeNative());
    return RawResponse.text(status: 204);
  },
);
```

The runtime forwards Axum body frames through a capacity-one Native Exchange
stream. The payload remains native-owned; Dart only transfers the stream
handle. Returning without transferring it cancels and releases the request
stream automatically.

To read the stream in Dart instead, adopt it with `NativeStreamReader` from
`native_exchange_runtime`; `copies()` yields Dart-owned chunks.

A route accepts one content type unless it lists more. Binary bodies take
`additionalContentTypes`, which may be exact types or the media ranges
`type/*` and `*/*`, and a route-specific `maxBytes`:

```dart
app.post(
  '/files',
  options: const RouteOptions(
    body: RequestBody.binaryStream(
      contentType: 'application/octet-stream', // what generated clients send
      additionalContentTypes: ['*/*'],
      maxBytes: 512 * 1024 * 1024,
    ),
  ),
  handler: (ctx) async {
    final type = ctx.req.header('content-type');
    // ...
  },
);
```

A request without a `Content-Type` header matches no type, not even `*/*`.

## WebSocket Frames

WebSocket routes can decode typed handshake query parameters and handle JSON
control messages, raw text, binary streams, or mixed protocols:

```dart
app.websocket(
  '/stream',
  options: const WebSocketOptions(query: JsonSchema.ref('StreamQuery')),
  onConnect: (socket) async {
    final query = socket.req.query<StreamQuery>();
    await socket.sendText('ready:${query.streamId}');

    await for (final frame in socket.messages.frames()) {
      switch (frame.kind) {
        case WebSocketMessageKind.text:
          await socket.sendJson({'echo': frame.text});
        case WebSocketMessageKind.binary:
          await socket.sendBinary(frame.bytes);
      }
    }
  },
);
```

For allocation-sensitive binary streams, take ownership of the native payload
and close it after all synchronous native consumers have borrowed its pointer:

```dart
await for (final payload in socket.messages.leasedBinary()) {
  try {
    final native = payload as NativeByteLease;
    waveform.addNativePcm16(
      pcm16LeBytesPtr: native.bytesPointer,
      byteLength: native.length,
    );
  } finally {
    payload.close();
  }
}
```

Reading `frame.bytes`, `messages.binary()`, WebTransport `datagrams()`, or
WebTransport `streams()` remains fully supported. Those compatibility APIs
copy a native lease lazily and release it immediately. WebTransport callers can
avoid the copy with `datagrams.leases()` and `streams.leases()`.

Text and JSON control frames are unchanged and can be mixed with leased binary
WebSocket frames through `messages.frames()`. Use `sendBinaryLease`,
`sendDatagramLease`, or `sendStreamLease` to send a native lease without a Dart
payload copy; normal text, JSON, and byte-list send methods remain available.

## Persistent WebTransport streams

Use the persistent stream API when one logical upload spans many chunks. It
emits peer-initiated streams when they open and exposes each received chunk as
a native lease instead of waiting for FIN and allocating one Dart `Uint8List`:

```dart
await for (final audio in transport.incomingStreams.unidirectional) {
  await for (final chunk in audio.leases()) {
    try {
      final native = chunk as NativeByteLease;
      waveform.addNativePcm16(
        pcm16LeBytesPtr: native.bytesPointer,
        byteLength: native.length,
      );
    } finally {
      chunk.close();
    }
  }
}
```

Servers can open a reliable sending stream with
`openUnidirectionalStream()` or a two-way control stream with
`openBidirectionalStream()`. `write()` completes after the native QUIC writer
has accepted every byte under congestion and flow control; `finish()` sends
FIN and waits for acknowledgment. `writeLease()` consumes a payload and can
borrow a native lease pointer without a Dart payload allocation. `reset()` and
receive-side `stop()` provide immediate cancellation with an application error
code. Runtime stream IDs and QUIC protocol stream IDs are both exposed.

The older `transport.streams.streams()` and `.leases()` APIs remain compatible
and still emit one completed unidirectional-stream payload. They are intended
for message-style traffic; allocation-sensitive streaming handlers should use
`incomingStreams`.

See [example/native_probe.dart](example/native_probe.dart) for the native asset
probe and [../dart_http_server/example/simple_http_server.dart](../dart_http_server/example/simple_http_server.dart)
for a larger application example that uses this runtime surface.

## Native binary responses

`NativeBinaryStreamResponse` transfers a `NativeByteStreamHandle` from another
native package directly into the Rust HTTP runtime. The runtime pulls one chunk
at a time on its blocking worker pool, propagates disconnect cancellation, and
never copies body chunks through Dart-managed memory. Use
`BinaryStreamResponse` when the producer is a normal Dart stream. Each chunk is
copied into native memory once and the producer keeps running while a credit
window has room: `app.listen(streamWindowChunks: 16, streamWindowBytes:
1024 * 1024)` bounds how much may be queued ahead of the client. A full window
waits (yielding to other Dart handlers) until the client drained half of it.
Large producer chunks are split into at most 256 KiB pieces. SSE responses use
the same window.

`app.listen(nativeStreamWorkers: 64, streamStallTimeout: Duration(minutes: 1))`
sets the native reader limit and the maximum time without source or transport
progress. These are the defaults. Native reader capacity is independent of
`workers`, which controls asynchronous I/O threads. When every reader is occupied,
additional native responses receive HTTP 503 instead of waiting in an unbounded
queue. Disconnects and stalled transfers cancel the source and release capacity.
Dart handlers still share an isolate, so synchronous application work must also
avoid blocking that isolate.

## Native Bindings

The low-level Dart FFI layer is generated with `package:ffigen`, not written by
hand.

- ABI header: `rust/include/dart_http_server_runtime.h`
- Generated Dart bindings: `lib/src/native/generated_bindings.dart`
- Regenerate after ABI changes:

```sh
cd packages/dart_http_server_runtime
dart run ffigen --config tool/ffigen.yaml
```

## Streaming limits and scheduling

WebSocket and WebTransport ingress limits follow native payload ownership.
Taking a binary frame does not free capacity: consume or close its lease to let
more frames arrive. Pausing a Dart subscription stops native dequeueing, and
frame delivery yields to other Dart requests. WebTransport persistent stream
slots remain occupied while their chunk leases are retained. Persistent chunks
also share the connection-wide ingress budget.

WebSocket `sendText`, `sendBinary`, and leased sends complete after the socket
write flushes. Await sends to apply backpressure. Concurrent callers share a
32-message / 8-MiB admission budget by default; excess sends fail immediately.
Configure `webSocketMaxPendingMessages`, `webSocketMaxPendingBytes`, and
`webSocketWriteStallTimeout` on `listen`. A stalled write expires after 30 seconds
by default; reads and local close commands continue independently.

WebTransport incoming unidirectional streams support either complete compatibility
payloads (`streams`) or persistent chunks (`incomingUnidirectional`). Subscribe to
the desired receive API before sending data; the first consumer chooses the mode.
The runtime does not retain an unused duplicate of the same stream. Persistent
stream writes have a bounded Dart queue and native write timeout.

Request bodies default to a 64-MiB limit. Set
`RustMiddleware.bodyLimit(maxBytes: ...)` to change it, or a body's `maxBytes`
to replace it for one route. Declared oversized uploads
receive HTTP 413 before Dart dispatch. Chunked bodies are capped while read; if a
streaming response has already sent its headers, an upload limit violation aborts
that response body. Buffered bodies of at least 64 KiB parse and validate on native
blocking workers, preserving I/O scheduling. Dart JSON, text and URL-encoded body
decoding uses separate workers above the same threshold: two active jobs, sixteen
queued jobs and a 256-MiB aggregate input budget. Exhausted decoding admission
returns HTTP 503. Route-specific model decoders still run in the request isolate.
