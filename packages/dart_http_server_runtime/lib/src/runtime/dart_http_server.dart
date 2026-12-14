import 'dart:async';
import 'dart:convert';
import 'dart:ffi';
import 'dart:io';
import 'dart:isolate';
import 'dart:typed_data';

import 'package:dart_http_core/dart_http_core.dart';
import 'package:native_exchange/native_exchange_ffi.dart' show NativeByteLease;
import 'package:json_schema/json_schema.dart';
import 'package:meta/meta.dart' show visibleForTesting;

import '../native/dart_http_native.dart';
import '../native/native_incoming_controller.dart';
import '../native/native_binary_payload_lease.dart';
import '../native/native_transport_web_socket.dart';
import '../native/native_transport_web_transport.dart';
import 'compiled_route.dart';
import 'compiled_route_table.dart';
import 'dart_http_codec.dart';
import 'dart_http_server_instance.dart';
import 'native_binary_stream_response.dart';
import 'open_api_document.dart';
import 'request_decoder.dart';
import 'response_writer.dart';
import 'rust_middleware.dart';
import 'transport_request.dart';

const _transportEventRequestReady = 1;
const _transportEventWebSocketOpened = 2;
const _transportEventWebSocketMessageReady = 3;
const _transportEventWebSocketClosed = 4;
const _transportEventWebTransportOpened = 5;
const _transportEventWebTransportDatagramReady = 6;
const _transportEventWebTransportClosed = 7;
const _transportEventWebTransportStreamReady = 8;
const _transportEventWebTransportPersistentStreamOpened = 9;
const _transportEventWebTransportStreamChunkReady = 10;
const _transportEventWebTransportStreamFinished = 11;
const _transportEventWebTransportOperationReady = 12;
const _transportEventBinaryStreamCredit = 13;
const _transportEventBinaryStreamClosed = 14;
const _transportEventWebSocketWriteCompleted = 15;
const _transportEventHandshakeAbandoned = 16;

/// Main application object for a Dart HTTP server.
///
/// A [DartHttp] instance owns the route registry, service factory, optional
/// JSON Schema registry, and native middleware configuration for one server.
class DartHttp<TServices> extends Router<TServices> {
  /// Creates a new application instance.
  DartHttp({
    this.services,
    OpenApiDocument? openApiDocument,
    List<RustMiddleware>? middlewares,
    List<HttpRequestObserver<TServices>>? requestObservers,
    DartHttpCodecRegistry codecs = DartHttpCodecRegistry.empty,
  }) : middlewares = List.unmodifiable(middlewares ?? const <RustMiddleware>[]),
       requestObservers = List.unmodifiable(requestObservers ?? <HttpRequestObserver<TServices>>[]),
       openApiDocument = openApiDocument ?? OpenApiDocument(),
       _codecRegistry = codecs;

  /// Factory used to build request-scoped services.
  final TServices Function()? services;

  /// Native middleware configuration applied before requests reach Dart.
  final List<RustMiddleware> middlewares;

  /// Dart-side request observers applied around every Dart HTTP route.
  final List<HttpRequestObserver<TServices>> requestObservers;

  /// Application-level OpenAPI metadata attached to the app.
  final OpenApiDocument openApiDocument;
  JsonSchemaRegistry? _schemaRegistry;
  DartHttpCodecRegistry _codecRegistry;
  _RustTransportSession? _session;
  Duration _streamStallTimeout = const Duration(minutes: 1);
  int _streamWindowChunks = NativeResponseStream.defaultWindowChunks;
  int _streamWindowBytes = NativeResponseStream.defaultWindowBytes;
  final Map<int, Completer<bool>> _pendingWebSocketWrites = {};
  Duration _webSocketWriteStallTimeout = const Duration(seconds: 30);
  final Map<int, _BinaryResponseProgress> _activeBinaryResponses = {};
  final Map<int, RequestContext<TServices>> _pendingWebSocketContexts =
      <int, RequestContext<TServices>>{};
  final Map<int, _ActiveWebSocketSession> _activeWebSocketSessions =
      <int, _ActiveWebSocketSession>{};
  final Map<int, RequestContext<TServices>> _pendingWebTransportContexts =
      <int, RequestContext<TServices>>{};
  final Map<int, _ActiveWebTransportSession> _activeWebTransportSessions =
      <int, _ActiveWebTransportSession>{};
  final Map<int, Completer<NativeWebTransportOperation>> _pendingWebTransportOperations =
      <int, Completer<NativeWebTransportOperation>>{};
  final Map<int, NativeWebTransportOperation> _earlyWebTransportOperations =
      <int, NativeWebTransportOperation>{};

  /// Number of accepted WebSocket and WebTransport handshakes whose session
  /// has not opened yet.
  @visibleForTesting
  int get pendingHandshakeContextCount =>
      _pendingWebSocketContexts.length + _pendingWebTransportContexts.length;

  /// Installed JSON Schema registry used for validation and manifests.
  JsonSchemaRegistry? get schemaRegistry => _schemaRegistry;

  /// Installed runtime codec registry used for request decoding.
  DartHttpCodecRegistry get codecRegistry => _codecRegistry;

  /// Installs the JSON Schema registry for this app.
  void installSchemaRegistry(JsonSchemaRegistry registry) {
    _schemaRegistry = registry;
  }

  /// Installs the runtime codec registry for this app.
  void installCodecRegistry(DartHttpCodecRegistry registry) {
    _codecRegistry = registry;
  }

  /// Builds the current OpenAPI JSON document for the registered routes.
  Map<String, Object?> buildOpenApiDocumentJson() {
    final compiledRoutes = _compileRoutes();
    return openApiDocument.toJson(
      routes: [...compiledRoutes.routes.where((route) => route.options.exposure.openApi)],
      schemaRegistry: _schemaRegistry,
    );
  }

  /// Starts the native HTTP server and begins handling requests.
  ///
  /// [host] controls the bind address used by the native listener. Keep the
  /// default loopback host for local-only development, or pass `0.0.0.0` /
  /// `::` when deploying behind a reverse proxy or in a container.
  ///
  /// When [port] is `0`, the runtime binds an ephemeral free port and returns
  /// the chosen port via the resulting [DartHttpServer].
  ///
  /// [workers] controls native asynchronous I/O workers. [nativeStreamWorkers]
  /// independently limits concurrent native response readers; excess native
  /// responses receive HTTP 503. Dart handlers still share their isolate.
  /// Binary transfers are canceled after [streamStallTimeout] without progress
  /// from either their source or the HTTP transport.
  ///
  /// Dart-produced [BinaryStreamResponse] and SSE bodies keep up to
  /// [streamWindowChunks] chunks (of at most 256 KiB) and [streamWindowBytes]
  /// bytes queued natively ahead of the client, so the producer is not paced
  /// by a round trip per chunk; a full window applies backpressure.
  Future<DartHttpServer> listen({
    String host = '127.0.0.1',
    required int port,
    int workers = 1,
    int nativeStreamWorkers = 64,
    Duration streamStallTimeout = const Duration(minutes: 1),
    int webSocketMaxPendingMessages = 32,
    int webSocketMaxPendingBytes = 8 * 1024 * 1024,
    Duration webSocketWriteStallTimeout = const Duration(seconds: 30),
    int streamWindowChunks = NativeResponseStream.defaultWindowChunks,
    int streamWindowBytes = NativeResponseStream.defaultWindowBytes,
  }) async {
    NativeResponseStream.checkWindow(streamWindowChunks, streamWindowBytes);
    final normalizedHost = host.trim();
    if (normalizedHost.isEmpty) {
      throw ArgumentError.value(host, 'host', 'Must not be empty.');
    }

    RangeError.checkNotNegative(workers, 'workers');
    if (workers == 0) {
      throw RangeError.value(workers, 'workers', 'Must be greater than zero.');
    }
    if (nativeStreamWorkers <= 0) {
      throw RangeError.value(nativeStreamWorkers, 'nativeStreamWorkers', 'Must be positive.');
    }
    if (streamStallTimeout.inMilliseconds <= 0) {
      throw ArgumentError.value(streamStallTimeout, 'streamStallTimeout', 'Must be positive.');
    }

    RangeError.checkValueInInterval(
      webSocketMaxPendingMessages,
      1,
      1 << 20,
      'webSocketMaxPendingMessages',
    );
    RangeError.checkValueInInterval(
      webSocketMaxPendingBytes,
      1,
      1 << 40,
      'webSocketMaxPendingBytes',
    );
    if (webSocketWriteStallTimeout.inMilliseconds <= 0) {
      throw ArgumentError.value(
        webSocketWriteStallTimeout,
        'webSocketWriteStallTimeout',
        'Must be positive.',
      );
    }
    _webSocketWriteStallTimeout = webSocketWriteStallTimeout;
    final existingSession = _session;
    if (existingSession != null) {
      throw StateError(
        'DartHttp is already listening on ${existingSession.host}:${existingSession.port}.',
      );
    }

    final compiledRoutes = _compileRoutes();
    _streamStallTimeout = streamStallTimeout;
    _streamWindowChunks = streamWindowChunks;
    _streamWindowBytes = streamWindowBytes;

    final session = await _RustTransportSession.start(
      host: normalizedHost,
      requestedPort: port,
      workers: workers,
      nativeStreamWorkers: nativeStreamWorkers,
      streamStallTimeout: streamStallTimeout,
      webSocketMaxPendingMessages: webSocketMaxPendingMessages,
      webSocketMaxPendingBytes: webSocketMaxPendingBytes,
      webSocketWriteStallTimeout: webSocketWriteStallTimeout,
      routesJson: compiledRoutes.nativeManifestJson(schemaRegistry: _schemaRegistry),
      middlewaresJson: _middlewaresJson(middlewares),
      onTransportEvent: (eventKind, eventId) async {
        await _handleTransportEvent(eventKind, eventId, compiledRoutes);
      },
    );
    _session = session;

    return DartHttpServer(
      host: session.host,
      port: session.port,
      onClose: () async {
        final currentSession = _session;
        if (currentSession == null) {
          return;
        }
        _session = null;
        for (final response in _activeBinaryResponses.values) {
          response.close();
        }
        for (final write in _pendingWebSocketWrites.values) {
          if (!write.isCompleted) write.complete(false);
        }
        _pendingWebSocketWrites.clear();
        await currentSession.close();
        _pendingWebSocketContexts.clear();
        for (final session in _activeWebSocketSessions.values.toList()) {
          session.messages.dispose();
        }
        _activeWebSocketSessions.clear();
        _pendingWebTransportContexts.clear();
        for (final session in _activeWebTransportSessions.values.toList()) {
          unawaited(session.close());
        }
        _activeWebTransportSessions.clear();
        for (final completer in _pendingWebTransportOperations.values) {
          completer.completeError(
            StateError('WebTransport server closed during native operation.'),
          );
        }
        _pendingWebTransportOperations.clear();
        _earlyWebTransportOperations.clear();
      },
    );
  }

  Future<void> _handleTransportEvent(
    int eventKind,
    int eventId,
    CompiledRouteTable<TServices> compiledRoutes,
  ) async {
    switch (eventKind) {
      case _transportEventWebSocketWriteCompleted:
        _pendingWebSocketWrites.remove(eventId.abs())?.complete(eventId > 0);
        return;
      case _transportEventBinaryStreamCredit:
        _activeBinaryResponses[eventId]?.grantCredit();
        return;
      case _transportEventBinaryStreamClosed:
        _activeBinaryResponses[eventId]?.close();
        return;
      case _transportEventHandshakeAbandoned:
        // The upgrade failed or the client left before the session opened.
        _pendingWebSocketContexts.remove(eventId);
        _pendingWebTransportContexts.remove(eventId);
        return;
      case _transportEventRequestReady:
        await _handleTransportRequest(eventId, compiledRoutes);
        return;
      case _transportEventWebSocketOpened:
        await _handleWebSocketOpened(eventId, compiledRoutes);
        return;
      case _transportEventWebSocketMessageReady:
        _drainWebSocketMessages(eventId);
        return;
      case _transportEventWebSocketClosed:
        await _handleWebSocketClosed(eventId);
        return;
      case _transportEventWebTransportOpened:
        await _handleWebTransportOpened(eventId, compiledRoutes);
        return;
      case _transportEventWebTransportDatagramReady:
        _drainWebTransportDatagrams(eventId);
        return;
      case _transportEventWebTransportClosed:
        await _handleWebTransportClosed(eventId);
        return;
      case _transportEventWebTransportStreamReady:
        _drainWebTransportStreams(eventId);
        return;
      case _transportEventWebTransportPersistentStreamOpened:
        _handleWebTransportPersistentStreamOpened(eventId);
        return;
      case _transportEventWebTransportStreamChunkReady:
        _drainWebTransportStreamChunks(eventId);
        return;
      case _transportEventWebTransportStreamFinished:
        await _handleWebTransportStreamFinished(eventId);
        return;
      case _transportEventWebTransportOperationReady:
        _handleWebTransportOperationReady(eventId);
        return;
    }
  }

  Future<void> _handleTransportRequest(
    int requestId,
    CompiledRouteTable<TServices> compiledRoutes,
  ) async {
    final requestLease = DartHttpNative.takeRequest(requestId);
    if (requestLease == null) {
      return;
    }
    final request = requestLease.request;
    final operationId = _transportOperationId(request, compiledRoutes);

    try {
      switch (request.requestKind) {
        case TransportRequestKind.http:
          await _handleHttpRequest(requestId, requestLease, compiledRoutes);
          return;
        case TransportRequestKind.webSocket:
          await _handleWebSocketHandshake(requestId, requestLease, compiledRoutes);
          return;
        case TransportRequestKind.webTransport:
          await _handleWebTransportHandshake(requestId, requestLease, compiledRoutes);
          return;
      }
    } on RequestDecodeCapacityException {
      DartHttpNative.tryRespond(
        requestId,
        status: 503,
        contentType: 'application/json',
        body: utf8.encode('{"code":"SERVER_BUSY"}'),
      );
    } on RequestDecodingException {
      _respondBadRequest(requestId);
    } catch (error, stackTrace) {
      stderr.writeln(
        'dart_http_server_runtime request handling failed for '
        '$operationId: $error',
      );
      stderr.writeln(stackTrace);
      _respondServerError(requestId);
    } finally {
      requestLease.dispose();
    }
  }

  Future<void> _handleHttpRequest(
    int requestId,
    NativeTransportRequestLease requestLease,
    CompiledRouteTable<TServices> compiledRoutes,
  ) async {
    final request = requestLease.request;
    final compiledRoute = compiledRoutes.routesById[request.routeId];
    if (compiledRoute == null) {
      _respondServerError(requestId);
      return;
    }

    final input = await decodeRequestInput(
      request,
      codecs: _codecRegistry,
      nativeRequest: requestLease.nativeRequest,
      paramsSchemaId: jsonSchemaRouteId(compiledRoute.options.params),
      querySchemaId: jsonSchemaRouteId(compiledRoute.options.query),
      headersSchemaId: jsonSchemaRouteId(compiledRoute.options.headers),
      paramsDecoder: compiledRoute.options.paramsDecoder,
      queryDecoder: compiledRoute.options.queryDecoder,
      body: compiledRoute.options.body,
    );
    final ctx = RequestContext<TServices>(services: _createServices(), req: input);
    await _observeHttpRequest(ctx, compiledRoute, () async {
      for (final guard in compiledRoute.guards) {
        final decisionResult = guard.authorize(ctx);
        final decision = decisionResult is Future<GuardResult>
            ? await decisionResult
            : decisionResult;
        if (!decision.isAllowed) {
          final response = encodeResponse(
            spec: compiledRoute.options.responses.success,
            body: decision.response,
            response: ctx.res,
          );
          DartHttpNative.tryRespond(
            requestId,
            status: response.status,
            contentType: response.contentType,
            body: response.bodyBytes,
            headers: response.headers,
          );
          return HttpRequestObservationResult(
            statusCode: response.status,
            responseBodySize: response.bodyBytes.length,
          );
        }
      }

      Object? body;
      try {
        final bodyResult = compiledRoute.route.handle(ctx);
        body = bodyResult is Future ? await bodyResult : bodyResult;
      } on ErrorResponse catch (error) {
        // Only publish a code explicitly declared for this route. Never turn
        // arbitrary exception messages into public response bodies.
        if (error.schema != null || !compiledRoute.options.responses.errors.contains(error)) {
          rethrow;
        }
        body = error.respond();
      }
      final nativeBinaryStreamResponse = _resolveNativeBinaryStreamResponse(body, ctx.res);
      if (nativeBinaryStreamResponse != null) {
        _streamNativeBinaryResponse(requestId, nativeBinaryStreamResponse);
        return HttpRequestObservationResult(
          statusCode: nativeBinaryStreamResponse.status,
          responseBodySize: nativeBinaryStreamResponse.contentLength,
        );
      }
      final binaryStreamResponse = _resolveBinaryStreamResponse(body, ctx.res);
      if (binaryStreamResponse != null) {
        await _streamBinaryResponse(requestId, binaryStreamResponse);
        return HttpRequestObservationResult(
          statusCode: binaryStreamResponse.status,
          responseBodySize: binaryStreamResponse.contentLength,
        );
      }
      final sseResponse = _resolveSseResponse(body, ctx.res);
      if (sseResponse != null) {
        await _streamSseResponse(requestId, sseResponse);
        return HttpRequestObservationResult(
          statusCode: compiledRoute.options.responses.success.status,
        );
      }

      final response = encodeResponse(
        spec: compiledRoute.options.responses.success,
        body: body,
        response: ctx.res,
      );

      DartHttpNative.tryRespond(
        requestId,
        status: response.status,
        contentType: response.contentType,
        body: response.bodyBytes,
        headers: response.headers,
      );
      return HttpRequestObservationResult(
        statusCode: response.status,
        responseBodySize: response.bodyBytes.length,
      );
    });
  }

  Future<HttpRequestObservationResult> _observeHttpRequest(
    RequestContext<TServices> ctx,
    CompiledRoute<TServices> route,
    Future<HttpRequestObservationResult> Function() next,
  ) {
    final request = HttpRequestObservation(
      method: route.method,
      route: route.path,
      operationId: route.options.operationId!,
      successStatusCode: route.options.responses.success.status,
    );
    Future<HttpRequestObservationResult> Function() wrapped = next;
    for (final observer in requestObservers.reversed) {
      final inner = wrapped;
      wrapped = () async {
        return observer.observe(context: ctx, request: request, next: inner);
      };
    }
    return wrapped();
  }

  Future<void> _waitForWebSocketWrite(int operationId) async {
    if (operationId <= 0) throw StateError('WebSocket closed or outgoing queue limit exceeded.');
    final completion = Completer<bool>();
    _pendingWebSocketWrites[operationId] = completion;
    try {
      final sent = await completion.future.timeout(
        _webSocketWriteStallTimeout + const Duration(seconds: 1),
      );
      if (!sent) throw StateError('WebSocket write cancelled or stalled.');
    } finally {
      _pendingWebSocketWrites.remove(operationId);
    }
  }

  Future<void> _handleWebSocketHandshake(
    int requestId,
    NativeTransportRequestLease requestLease,
    CompiledRouteTable<TServices> compiledRoutes,
  ) async {
    final request = requestLease.request;
    final compiledRoute = compiledRoutes.webSocketRoutesById[request.routeId];
    if (compiledRoute == null) {
      _respondServerError(requestId);
      return;
    }

    final input = await decodeRequestInput(
      request,
      codecs: _codecRegistry,
      nativeRequest: null,
      paramsSchemaId: jsonSchemaRouteId(compiledRoute.options.params),
      querySchemaId: jsonSchemaRouteId(compiledRoute.options.query),
      headersSchemaId: null,
      paramsDecoder: compiledRoute.options.paramsDecoder,
      queryDecoder: compiledRoute.options.queryDecoder,
      body: null,
    );
    final ctx = RequestContext<TServices>(services: _createServices(), req: input);
    for (final guard in compiledRoute.guards) {
      final decision = await Future.sync(() => guard.authorize(ctx));
      if (!decision.isAllowed) {
        final response = encodeResponse(
          spec: ResponseSpec.text(),
          body: decision.response,
          response: ctx.res,
        );
        DartHttpNative.tryRespond(
          requestId,
          status: response.status,
          contentType: response.contentType,
          body: response.bodyBytes,
          headers: response.headers,
        );
        return;
      }
    }

    _pendingWebSocketContexts[requestId] = ctx;
    final accepted = DartHttpNative.acceptWebSocket(requestId, headers: ctx.res.headers);
    if (!accepted) {
      _pendingWebSocketContexts.remove(requestId);
      _respondServerError(requestId);
    }
  }

  Future<void> _handleWebSocketOpened(
    int sessionId,
    CompiledRouteTable<TServices> compiledRoutes,
  ) async {
    final connection = DartHttpNative.takeWebSocketConnection(sessionId);
    if (connection == null) {
      return;
    }

    final compiledRoute = compiledRoutes.webSocketRoutesById[connection.routeId];
    if (compiledRoute == null) {
      DartHttpNative.webSocketClose(
        sessionId,
        reason: 'No Dart WebSocket route registered for ${connection.routeId}.',
      );
      return;
    }

    final requestContext =
        _pendingWebSocketContexts.remove(connection.requestId) ??
        RequestContext<TServices>(
          services: _createServices(),
          req: RequestInput(
            params: Map<String, String>.unmodifiable(connection.pathParams),
            query: Map<String, String>.unmodifiable(connection.query),
            headers: Map<String, String>.unmodifiable(connection.headers),
          ),
        );

    late final _ActiveWebSocketSession activeSession;
    activeSession = _ActiveWebSocketSession(
      NativeIncomingController<WebSocketMessage>(
        take: () {
          final message = DartHttpNative.takeWebSocketMessage(sessionId);
          if (message == null) return null;
          if (message.bodyLease case final lease?) activeSession.track(lease);
          if (message.release case final release?) activeSession.messages.holdRelease(release);
          return _decodeWebSocketMessage(message);
        },
        discard: (message) => message.close(),
        cancel: () {
          DartHttpNative.webSocketClose(sessionId);
        },
      ),
    );
    _activeWebSocketSessions[sessionId] = activeSession;

    final socket = WebSocketContext<TServices>.fromRequest(
      request: requestContext,
      messages: IncomingWebSocketMessages(activeSession.messages.stream),
      sendText: (value) => _sendWebSocketText(sessionId, value, _waitForWebSocketWrite),
      sendBinary: (value) => _sendWebSocketBinary(sessionId, value, _waitForWebSocketWrite),
      sendBinaryLease: (lease) =>
          _sendWebSocketBinaryLease(sessionId, lease, _waitForWebSocketWrite),
      sendJson: (value) => _sendWebSocketJson(sessionId, value, _waitForWebSocketWrite),
      close: ([code, reason]) async {
        DartHttpNative.webSocketClose(sessionId, code: code, reason: reason);
      },
    );

    activeSession.task = Future.sync(() => compiledRoute.route.onConnect(socket))
        .catchError((Object error, StackTrace stackTrace) {
          stderr.writeln(
            'dart_http_server_runtime websocket handling failed for '
            '${compiledRoute.options.operationId}: $error',
          );
          stderr.writeln(stackTrace);
        })
        .whenComplete(() async {
          _activeWebSocketSessions.remove(sessionId);
          activeSession.messages.dispose();
          activeSession.closeLeases();
          DartHttpNative.webSocketClose(sessionId);
        });

    _drainWebSocketMessages(sessionId);
  }

  void _drainWebSocketMessages(int sessionId) =>
      _activeWebSocketSessions[sessionId]?.messages.wake();

  Future<void> _handleWebSocketClosed(int sessionId) async {
    try {
      // Drain frames posted immediately before the terminal notification
      // before exposing done to the route handler.
      _drainWebSocketMessages(sessionId);
      final session = _activeWebSocketSessions[sessionId];
      await session?.messages.close();
    } finally {
      DartHttpNative.releaseWebSocketSession(sessionId);
    }
  }

  Future<void> _handleWebTransportHandshake(
    int requestId,
    NativeTransportRequestLease requestLease,
    CompiledRouteTable<TServices> compiledRoutes,
  ) async {
    final request = requestLease.request;
    final compiledRoute = compiledRoutes.webTransportRoutesById[request.routeId];
    if (compiledRoute == null) {
      _respondServerError(requestId);
      return;
    }

    final input = await decodeRequestInput(
      request,
      codecs: _codecRegistry,
      nativeRequest: null,
      paramsSchemaId: null,
      querySchemaId: null,
      headersSchemaId: null,
      body: null,
    );
    final ctx = RequestContext<TServices>(services: _createServices(), req: input);
    for (final guard in compiledRoute.guards) {
      final decision = await Future.sync(() => guard.authorize(ctx));
      if (!decision.isAllowed) {
        final response = encodeResponse(
          spec: ResponseSpec.text(),
          body: decision.response,
          response: ctx.res,
        );
        DartHttpNative.tryRespond(
          requestId,
          status: response.status,
          contentType: response.contentType,
          body: response.bodyBytes,
          headers: response.headers,
        );
        return;
      }
    }

    _pendingWebTransportContexts[requestId] = ctx;
    final accepted = DartHttpNative.acceptWebTransport(requestId, headers: ctx.res.headers);
    if (!accepted) {
      _pendingWebTransportContexts.remove(requestId);
      _respondServerError(requestId);
    }
  }

  Future<void> _handleWebTransportOpened(
    int sessionId,
    CompiledRouteTable<TServices> compiledRoutes,
  ) async {
    final connection = DartHttpNative.takeWebTransportConnection(sessionId);
    if (connection == null) {
      return;
    }

    final compiledRoute = compiledRoutes.webTransportRoutesById[connection.routeId];
    if (compiledRoute == null) {
      DartHttpNative.webTransportClose(
        sessionId,
        reason: 'No Dart WebTransport route registered for ${connection.routeId}.',
      );
      return;
    }

    final requestContext =
        _pendingWebTransportContexts.remove(connection.requestId) ??
        RequestContext<TServices>(
          services: _createServices(),
          req: RequestInput(
            params: Map<String, String>.unmodifiable(connection.pathParams),
            query: Map<String, String>.unmodifiable(connection.query),
            headers: Map<String, String>.unmodifiable(connection.headers),
          ),
        );

    late final _ActiveWebTransportSession activeSession;
    activeSession = _ActiveWebTransportSession(
      sessionId,
      NativeIncomingController<BinaryPayloadLease>(
        take: () {
          final value = DartHttpNative.takeWebTransportDatagram(sessionId);
          if (value == null) return null;
          activeSession.track(value.bodyLease);
          return value.bodyLease;
        },
        discard: (lease) => lease.close(),
        cancel: () {
          DartHttpNative.webTransportClose(sessionId);
        },
      ),
      NativeIncomingController<BinaryPayloadLease>(
        take: () {
          final value = DartHttpNative.takeWebTransportStream(sessionId);
          if (value == null) return null;
          activeSession.track(value.bodyLease);
          return value.bodyLease;
        },
        onListen: () {
          for (final stream in activeSession.persistentStreams.values) {
            _selectWebTransportCompatibilityReceive(stream);
          }
        },
        discard: (lease) => lease.close(),
        cancel: () {
          DartHttpNative.webTransportClose(sessionId);
        },
      ),
      StreamController<WebTransportReceiveStream>(),
      StreamController<WebTransportBidirectionalStream>(),
    );
    _activeWebTransportSessions[sessionId] = activeSession;

    final transport = WebTransportContext<TServices>.fromRequest(
      request: requestContext,
      datagrams: IncomingWebTransportDatagrams.leased(activeSession.datagrams.stream),
      streams: IncomingWebTransportStreams.leased(activeSession.streams.stream),
      incomingStreams: IncomingWebTransportReceiveStreams(
        unidirectional: activeSession.unidirectional.stream,
        bidirectional: activeSession.bidirectional.stream,
      ),
      sendDatagram: (value) => _sendWebTransportDatagram(sessionId, value),
      sendDatagramLease: (lease) => _sendWebTransportDatagramLease(sessionId, lease),
      sendStream: (value) => _sendWebTransportStream(sessionId, value),
      sendStreamLease: (lease) => _sendWebTransportStreamLease(sessionId, lease),
      openUnidirectionalStream: () => _openWebTransportUnidirectionalStream(activeSession),
      openBidirectionalStream: () => _openWebTransportBidirectionalStream(activeSession),
      close: ([code, reason]) async {
        DartHttpNative.webTransportClose(sessionId, code: code, reason: reason);
      },
    );

    activeSession.task = Future.sync(() => compiledRoute.route.onConnect(transport))
        .catchError((Object error, StackTrace stackTrace) {
          stderr.writeln(
            'dart_http_server_runtime webtransport handling failed '
            'for ${compiledRoute.options.operationId}: $error',
          );
          stderr.writeln(stackTrace);
        })
        .whenComplete(() async {
          _activeWebTransportSessions.remove(sessionId);
          await activeSession.close();
          activeSession.closeLeases();
          DartHttpNative.webTransportClose(sessionId);
        });

    _drainWebTransportDatagrams(sessionId);
    _drainWebTransportStreams(sessionId);
  }

  void _drainWebTransportDatagrams(int sessionId) =>
      _activeWebTransportSessions[sessionId]?.datagrams.wake();

  Future<void> _handleWebTransportClosed(int sessionId) async {
    final session = _activeWebTransportSessions[sessionId];
    if (session == null) return;
    unawaited(session.datagrams.close());
    unawaited(session.streams.close());
    unawaited(session.unidirectional.close());
    unawaited(session.bidirectional.close());
    for (final stream in session.persistentStreams.values) {
      unawaited(stream.chunks.close());
    }
  }

  void _drainWebTransportStreams(int sessionId) =>
      _activeWebTransportSessions[sessionId]?.streams.wake();

  void _handleWebTransportPersistentStreamOpened(int streamId) {
    final info = DartHttpNative.takeWebTransportStreamInfo(streamId);
    if (info == null) return;
    final session = _activeWebTransportSessions[info.sessionId];
    if (session == null) return;
    final stream = _registerWebTransportPersistentStream(session, info);
    _selectWebTransportCompatibilityReceive(stream);
    if (stream.compatibilityReceive) return;
    switch (info.kind) {
      case 1:
        session.unidirectional.add(stream.receive);
      case 2:
        session.bidirectional.add(
          WebTransportBidirectionalStream(receive: stream.receive, send: stream.send),
        );
      default:
        unawaited(stream.chunks.close());
        return;
    }
    _drainWebTransportStreamChunks(streamId);
  }

  void _drainWebTransportStreamChunks(int streamId) =>
      _activeWebTransportStream(streamId)?.chunks.wake();

  Future<void> _handleWebTransportStreamFinished(int streamId) async {
    final stream = _activeWebTransportStream(streamId);
    final terminal = DartHttpNative.takeWebTransportStreamTerminal(streamId);
    if (stream == null || terminal == null) return;
    _drainWebTransportStreamChunks(streamId);
    if (terminal.error.isNotEmpty && terminal.error != 'receive stopped locally') {
      stream.chunks.addError(StateError('WebTransport stream $streamId ended: ${terminal.error}'));
    }
    if (stream.compatibilityReceive) {
      stream.chunks.dispose();
    } else {
      await stream.chunks.close();
    }
    stream.session.persistentStreams.remove(streamId);
  }

  void _handleWebTransportOperationReady(int operationId) {
    final operation = DartHttpNative.takeWebTransportOperation(operationId);
    if (operation == null) return;
    final completer = _pendingWebTransportOperations.remove(operationId);
    if (completer != null) {
      completer.complete(operation);
    } else {
      _earlyWebTransportOperations[operationId] = operation;
    }
  }

  Future<NativeWebTransportOperation> _waitForWebTransportOperation(
    int operationId,
    String action,
  ) async {
    if (operationId == 0) {
      throw StateError('Failed to submit WebTransport $action.');
    }
    final early = _earlyWebTransportOperations.remove(operationId);
    final operation =
        early ??
        await (_pendingWebTransportOperations[operationId] =
                Completer<NativeWebTransportOperation>())
            .future;
    if (!operation.succeeded) {
      throw StateError(
        'WebTransport $action failed${operation.error.isEmpty ? '.' : ': ${operation.error}'}',
      );
    }
    return operation;
  }

  Future<WebTransportSendStream> _openWebTransportUnidirectionalStream(
    _ActiveWebTransportSession session,
  ) async {
    final operation = await _waitForWebTransportOperation(
      DartHttpNative.webTransportOpenUnidirectionalStream(session.sessionId),
      'unidirectional stream open',
    );
    final stream = _registerWebTransportPersistentStreamFromOperation(session, operation);
    return stream.send;
  }

  Future<WebTransportBidirectionalStream> _openWebTransportBidirectionalStream(
    _ActiveWebTransportSession session,
  ) async {
    final operation = await _waitForWebTransportOperation(
      DartHttpNative.webTransportOpenBidirectionalStream(session.sessionId),
      'bidirectional stream open',
    );
    final stream = _registerWebTransportPersistentStreamFromOperation(session, operation);
    _drainWebTransportStreamChunks(stream.id);
    return WebTransportBidirectionalStream(receive: stream.receive, send: stream.send);
  }

  _ActiveWebTransportStream _registerWebTransportPersistentStreamFromOperation(
    _ActiveWebTransportSession session,
    NativeWebTransportOperation operation,
  ) => _registerWebTransportPersistentStream(
    session,
    NativeWebTransportStreamInfo(
      sessionId: operation.sessionId,
      streamId: operation.streamId,
      protocolId: operation.protocolId,
      kind: operation.kind == 1 ? 3 : 4,
    ),
  );

  void _selectWebTransportCompatibilityReceive(_ActiveWebTransportStream stream) {
    if (stream.kind != 1 || !stream.session.streams.hasListener || stream.chunks.hasListener) {
      return;
    }
    if (DartHttpNative.webTransportStreamReceiveMode(stream.id, 2)) {
      stream.compatibilityReceive = true;
    }
  }

  _ActiveWebTransportStream _registerWebTransportPersistentStream(
    _ActiveWebTransportSession session,
    NativeWebTransportStreamInfo info,
  ) {
    final existing = session.persistentStreams[info.streamId];
    if (existing != null) return existing;
    late final _ActiveWebTransportStream stream;
    late final NativeIncomingController<BinaryPayloadLease> chunks;
    chunks = NativeIncomingController<BinaryPayloadLease>(
      take: () {
        final value = DartHttpNative.takeWebTransportStreamChunk(info.streamId);
        if (value == null) return null;
        session.track(value.bodyLease);
        return value.bodyLease;
      },
      onListen: () {
        if (!DartHttpNative.webTransportStreamReceiveMode(info.streamId, 1)) {
          chunks.addError(StateError('WebTransport receive mode is already selected or closed.'));
        }
      },
      discard: (lease) => lease.close(),
      cancel: () {
        final operation = DartHttpNative.webTransportStreamStop(info.streamId, 0);
        if (operation > 0) {
          unawaited(
            _waitForWebTransportOperation(
              operation,
              'stream stop',
            ).then<void>((_) {}, onError: (Object _, StackTrace _) {}),
          );
        }
      },
    );
    final receive = WebTransportReceiveStream(
      id: info.streamId,
      protocolId: info.protocolId,
      leases: chunks.stream,
      stop: ([errorCode = 0]) async {
        await _waitForWebTransportOperation(
          DartHttpNative.webTransportStreamStop(info.streamId, errorCode),
          'stream stop',
        );
      },
    );
    final send = WebTransportSendStream(
      id: info.streamId,
      protocolId: info.protocolId,
      write: (value) => stream.enqueueSend(() async {
        await _waitForWebTransportOperation(
          DartHttpNative.webTransportStreamWrite(info.streamId, value),
          'stream write',
        );
      }, bytes: value.length),
      writeLease: (lease) => stream.enqueueSend(() async {
        try {
          final operationId = switch (lease) {
            NativeByteLease(:final bytesPointer, :final length) =>
              DartHttpNative.webTransportStreamWriteNative(
                info.streamId,
                bodyPtr: bytesPointer,
                bodyLength: length,
              ),
            _ => DartHttpNative.webTransportStreamWrite(info.streamId, lease.bytesView),
          };
          await _waitForWebTransportOperation(operationId, 'stream write');
        } finally {
          lease.close();
        }
      }, bytes: lease.length),
      finish: () => stream.enqueueSend(() async {
        await _waitForWebTransportOperation(
          DartHttpNative.webTransportStreamFinish(info.streamId),
          'stream finish',
        );
      }),
      reset: ([errorCode = 0]) => stream.enqueueSend(() async {
        await _waitForWebTransportOperation(
          DartHttpNative.webTransportStreamReset(info.streamId, errorCode),
          'stream reset',
        );
      }),
    );
    stream = _ActiveWebTransportStream(
      id: info.streamId,
      kind: info.kind,
      session: session,
      chunks: chunks,
      receive: receive,
      send: send,
    );
    session.persistentStreams[info.streamId] = stream;
    return stream;
  }

  _ActiveWebTransportStream? _activeWebTransportStream(int streamId) {
    for (final session in _activeWebTransportSessions.values) {
      final stream = session.persistentStreams[streamId];
      if (stream != null) return stream;
    }
    return null;
  }

  SseResponse? _resolveSseResponse(Object? body, ResponseBuilder response) {
    if (body case final SseResponse response) {
      return response;
    }

    final override = response.hasBodyOverride ? response.bodyOverride : null;
    return override is SseResponse ? override : null;
  }

  BinaryStreamResponse? _resolveBinaryStreamResponse(Object? body, ResponseBuilder response) {
    if (body case final BinaryStreamResponse response) {
      return response;
    }

    final override = response.hasBodyOverride ? response.bodyOverride : null;
    return override is BinaryStreamResponse ? override : null;
  }

  NativeBinaryStreamResponse? _resolveNativeBinaryStreamResponse(
    Object? body,
    ResponseBuilder response,
  ) {
    if (body case final NativeBinaryStreamResponse response) {
      return response;
    }

    final override = response.hasBodyOverride ? response.bodyOverride : null;
    return override is NativeBinaryStreamResponse ? override : null;
  }

  void _streamNativeBinaryResponse(int requestId, NativeBinaryStreamResponse response) {
    final transfer = response.body.takeNative();
    DartHttpNative.startNativeBinaryStreamResponse(
      requestId,
      status: response.status,
      contentType: response.contentType,
      contentLength: response.contentLength,
      headers: response.headers,
      body: transfer,
    );
  }

  Future<void> _streamBinaryResponse(int requestId, BinaryStreamResponse response) async {
    var finished = false;
    final progress = _BinaryResponseProgress();
    _activeBinaryResponses[requestId] = progress;
    final iterator = StreamIterator(response.body);
    NativeResponseStream? stream;
    try {
      stream = DartHttpNative.startBinaryStreamResponse(
        requestId,
        status: response.status,
        contentType: response.contentType,
        contentLength: response.contentLength,
        headers: response.headers,
        windowChunks: _streamWindowChunks,
        windowBytes: _streamWindowBytes,
      );
      if (stream == null) {
        return;
      }

      while (await progress.waitFor(iterator.moveNext(), _streamStallTimeout)) {
        if (progress.closed) break;
        if (!await _writeStreamChunk(stream, progress, iterator.current)) return;
      }
      finished = !progress.closed;
    } finally {
      _activeBinaryResponses.remove(requestId);
      try {
        if (finished) {
          stream?.finish();
        } else {
          stream?.abort();
        }
      } finally {
        try {
          await response.dispose();
        } finally {
          await iterator.cancel();
        }
      }
    }
  }

  /// Writes one producer chunk, split at [NativeResponseStream.maxChunkBytes].
  ///
  /// Each piece is copied into native memory once and the producer continues
  /// immediately while the credit window has room; a full window waits (up to
  /// the stall timeout) for the client to drain half of it. Returns `false`
  /// once the stream no longer accepts data.
  Future<bool> _writeStreamChunk(
    NativeResponseStream stream,
    _BinaryResponseProgress progress,
    List<int> chunk,
  ) async {
    final bytes = chunk is Uint8List ? chunk : Uint8List.fromList(chunk);
    const pieceSize = NativeResponseStream.maxChunkBytes;
    for (var offset = 0; offset < bytes.length; offset += pieceSize) {
      final end = offset + pieceSize < bytes.length ? offset + pieceSize : bytes.length;
      final piece = offset == 0 && end == bytes.length
          ? bytes
          : Uint8List.sublistView(bytes, offset, end);
      switch (stream.write(piece)) {
        case NativeResponseStreamWrite.rejected:
          return false;
        case NativeResponseStreamWrite.accepted:
          break;
        case NativeResponseStreamWrite.windowFull:
          if (!await progress.waitFor(progress.nextCredit(), _streamStallTimeout)) return false;
      }
    }
    return true;
  }

  Future<void> _streamSseResponse(int requestId, SseResponse response) async {
    // SSE reuses the credit-windowed stream: encoded events are queued ahead
    // of the client up to the window (backpressure beyond it), and the native
    // closed event cancels the event subscription when the client disconnects.
    final progress = _BinaryResponseProgress();
    _activeBinaryResponses[requestId] = progress;
    final iterator = StreamIterator(response.events);
    var finished = false;
    NativeResponseStream? stream;
    try {
      stream = DartHttpNative.startSseResponse(
        requestId,
        status: response.status,
        headers: _defaultSseHeaders(response.headers),
        windowChunks: _streamWindowChunks,
        windowBytes: _streamWindowBytes,
      );
      if (stream == null) return;

      // Idle SSE streams are normal, so waiting for the next event has no
      // stall timeout; only a full window the client does not drain does.
      while (await progress.waitFor(iterator.moveNext(), null)) {
        if (progress.closed) break;
        final bytes = utf8.encode(iterator.current.encode());
        if (!await _writeStreamChunk(stream, progress, bytes)) return;
      }
      finished = !progress.closed;
    } finally {
      _activeBinaryResponses.remove(requestId);
      try {
        if (finished) {
          stream?.finish();
        } else {
          stream?.abort();
        }
      } finally {
        await iterator.cancel();
      }
    }
  }

  List<HttpHeader> _defaultSseHeaders(List<HttpHeader> headers) {
    final hasCacheControl = headers.any((header) => header.name.toLowerCase() == 'cache-control');
    final hasBufferingHint = headers.any(
      (header) => header.name.toLowerCase() == 'x-accel-buffering',
    );

    return [
      ...headers,
      if (!hasCacheControl) const HttpHeader('Cache-Control', 'no-cache'),
      if (!hasBufferingHint) const HttpHeader('X-Accel-Buffering', 'no'),
    ];
  }

  String _transportOperationId(
    TransportRequest request,
    CompiledRouteTable<TServices> compiledRoutes,
  ) {
    return switch (request.requestKind) {
          TransportRequestKind.http =>
            compiledRoutes.routesById[request.routeId]?.options.operationId,
          TransportRequestKind.webSocket =>
            compiledRoutes.webSocketRoutesById[request.routeId]?.options.operationId,
          TransportRequestKind.webTransport =>
            compiledRoutes.webTransportRoutesById[request.routeId]?.options.operationId,
        } ??
        request.routeId;
  }

  void _respondServerError(int requestId) {
    final response = encodeServerError();
    DartHttpNative.tryRespond(
      requestId,
      status: response.status,
      contentType: response.contentType,
      body: response.bodyBytes,
      headers: response.headers,
    );
  }

  void _respondBadRequest(int requestId) {
    final response = encodeBadRequest();
    DartHttpNative.tryRespond(
      requestId,
      status: response.status,
      contentType: response.contentType,
      body: response.bodyBytes,
      headers: response.headers,
    );
  }

  TServices _createServices() {
    final factory = services;
    if (factory != null) {
      return factory();
    }

    if (null is TServices) {
      return null as TServices;
    }

    throw StateError('No services factory configured. Pass services: () => ... to DartHttp.');
  }

  CompiledRouteTable<TServices> _compileRoutes() {
    return CompiledRouteTable.fromRegistrations(routeRegistry.registrations);
  }
}

Object? _normalizeWebSocketJson(Object? value) {
  switch (value) {
    case null:
    case bool():
    case num():
    case String():
      return value;
    case List():
      return value.map(_normalizeWebSocketJson).toList(growable: false);
    case Map():
      return {
        for (final entry in value.entries)
          entry.key.toString(): _normalizeWebSocketJson(entry.value),
      };
    case JsonEncodable():
      return _normalizeWebSocketJson(value.toJson());
    default:
      throw StateError('WebSocket payload of type ${value.runtimeType} is not JSON encodable.');
  }
}

Future<void> _sendWebSocketText(
  int sessionId,
  String value,
  Future<void> Function(int) wait,
) async {
  await wait(DartHttpNative.webSocketSendText(sessionId, value));
}

Future<void> _sendWebSocketBinary(
  int sessionId,
  List<int> value,
  Future<void> Function(int) wait,
) async {
  await wait(DartHttpNative.webSocketSendBinary(sessionId, value));
}

Future<void> _sendWebSocketBinaryLease(
  int sessionId,
  BinaryPayloadLease lease,
  Future<void> Function(int) wait,
) async {
  final sent = switch (lease) {
    NativeByteLease(:final bytesPointer, :final length) => DartHttpNative.webSocketSendNativeBinary(
      sessionId,
      bodyPtr: bytesPointer,
      bodyLength: length,
    ),
    _ => DartHttpNative.webSocketSendBinary(sessionId, lease.bytesView),
  };
  await wait(sent);
}

Future<void> _sendWebSocketJson(
  int sessionId,
  Object? value,
  Future<void> Function(int) wait,
) async {
  final encoded = jsonEncode(_normalizeWebSocketJson(value));
  await wait(DartHttpNative.webSocketSendText(sessionId, encoded));
}

Future<void> _sendWebTransportDatagram(int sessionId, List<int> value) async {
  if (!DartHttpNative.webTransportSendDatagram(sessionId, value)) {
    throw StateError('Failed to send WebTransport datagram for $sessionId.');
  }
}

Future<void> _sendWebTransportDatagramLease(int sessionId, BinaryPayloadLease lease) async {
  final sent = switch (lease) {
    NativeByteLease(:final bytesPointer, :final length) =>
      DartHttpNative.webTransportSendNativeDatagram(
        sessionId,
        bodyPtr: bytesPointer,
        bodyLength: length,
      ),
    _ => DartHttpNative.webTransportSendDatagram(sessionId, lease.bytesView),
  };
  if (!sent) {
    throw StateError('Failed to send WebTransport datagram for $sessionId.');
  }
}

Future<void> _sendWebTransportStream(int sessionId, List<int> value) async {
  if (!DartHttpNative.webTransportSendStream(sessionId, value)) {
    throw StateError('Failed to send WebTransport stream for $sessionId.');
  }
}

Future<void> _sendWebTransportStreamLease(int sessionId, BinaryPayloadLease lease) async {
  final sent = switch (lease) {
    NativeByteLease(:final bytesPointer, :final length) =>
      DartHttpNative.webTransportSendNativeStream(
        sessionId,
        bodyPtr: bytesPointer,
        bodyLength: length,
      ),
    _ => DartHttpNative.webTransportSendStream(sessionId, lease.bytesView),
  };
  if (!sent) {
    throw StateError('Failed to send WebTransport stream payload for $sessionId.');
  }
}

WebSocketMessage _decodeWebSocketMessage(NativeWebSocketMessage message) {
  return switch (message.kind) {
    NativeWebSocketMessageKind.text => WebSocketMessage.text(utf8.decode(message.body!)),
    NativeWebSocketMessageKind.binary => WebSocketMessage.leasedBinary(message.bodyLease!),
  };
}

// Keep only the current wait cancellable. Racing every chunk against one
// long-lived disconnect future would retain a listener for every sent chunk.
final class _BinaryResponseProgress {
  bool closed = false;
  Completer<bool>? _waiting;
  Completer<bool>? _credit;

  /// Completes with `true` at the stream's next credit event.
  Future<bool> nextCredit() => (_credit = Completer<bool>()).future;

  void grantCredit() {
    final credit = _credit;
    _credit = null;
    if (credit != null && !credit.isCompleted) credit.complete(true);
  }

  void close() {
    closed = true;
    final waiting = _waiting;
    if (waiting != null && !waiting.isCompleted) waiting.complete(false);
  }

  Future<bool> waitFor(Future<bool> progress, Duration? timeout) async {
    if (closed) {
      progress.ignore();
      return false;
    }
    final waiting = Completer<bool>();
    _waiting = waiting;
    unawaited(
      progress.then(
        (value) {
          if (!waiting.isCompleted) waiting.complete(value);
        },
        onError: (Object error, StackTrace stackTrace) {
          if (!waiting.isCompleted) waiting.completeError(error, stackTrace);
        },
      ),
    );
    try {
      if (timeout == null) return await waiting.future;
      return await waiting.future.timeout(
        timeout,
        onTimeout: () {
          close();
          return false;
        },
      );
    } finally {
      _waiting = null;
    }
  }
}

final class _RustTransportSession {
  _RustTransportSession._({
    required this.serverId,
    required this.host,
    required this.port,
    required this.events,
  });

  final int serverId;
  final String host;
  final int port;
  final ReceivePort events;
  var _closed = false;

  static Future<_RustTransportSession> start({
    required String host,
    required int requestedPort,
    required int workers,
    required int nativeStreamWorkers,
    required Duration streamStallTimeout,
    required int webSocketMaxPendingMessages,
    required int webSocketMaxPendingBytes,
    required Duration webSocketWriteStallTimeout,
    required String routesJson,
    required String middlewaresJson,
    required Future<void> Function(int eventKind, int eventId) onTransportEvent,
  }) async {
    final events = ReceivePort('dart_http_server_runtime transport events');
    events.listen((message) {
      if (message is! int) return;
      final (eventKind, eventId) = DartHttpNative.decodeTransportEvent(message);
      unawaited(onTransportEvent(eventKind, eventId));
    });
    final NativeServerStartResult startResult;
    try {
      startResult = DartHttpNative.startServer(
        host,
        requestedPort,
        workers: workers,
        nativeStreamWorkers: nativeStreamWorkers,
        streamStallTimeout: streamStallTimeout,
        webSocketMaxPendingMessages: webSocketMaxPendingMessages,
        webSocketMaxPendingBytes: webSocketMaxPendingBytes,
        webSocketWriteStallTimeout: webSocketWriteStallTimeout,
        routesJson: routesJson,
        middlewaresJson: middlewaresJson,
        eventPort: events.sendPort.nativePort,
      );
    } catch (_) {
      events.close();
      rethrow;
    }
    if (startResult.port <= 0 || startResult.serverId <= 0) {
      events.close();
      throw StateError('Failed to start Rust-backed transport runtime.');
    }

    return _RustTransportSession._(
      serverId: startResult.serverId,
      host: host,
      port: startResult.port,
      events: events,
    );
  }

  Future<void> close() async {
    if (_closed) {
      return;
    }
    _closed = true;
    DartHttpNative.stopServerById(serverId);
    events.close();
  }
}

String _middlewaresJson(List<RustMiddleware> middlewares) {
  return jsonEncode({'middlewares': middlewares.map(_middlewareJson).toList(growable: false)});
}

Map<String, Object?> _middlewareJson(RustMiddleware middleware) {
  return {
    'name': middleware.name,
    if (middleware.configuration case final configuration?)
      'configuration': _middlewareConfigurationJson(configuration),
  };
}

Map<String, Object?> _middlewareConfigurationJson(RustMiddlewareConfiguration configuration) {
  return switch (configuration) {
    RustCorsMiddlewareConfiguration() => {
      'allowOrigins': configuration.allowOrigins,
      'allowHeaders': configuration.allowHeaders,
      'exposeHeaders': configuration.exposeHeaders,
    },
    RustTracingMiddlewareConfiguration() => {
      if (configuration.openTelemetry case final openTelemetry?)
        'openTelemetry': {
          'serviceName': openTelemetry.serviceName,
          'endpoint': openTelemetry.endpoint,
        },
    },
    RustBodyLimitMiddlewareConfiguration() => {'maxBytes': configuration.maxBytes},
  };
}

final class _ActiveWebSocketSession {
  _ActiveWebSocketSession(this.messages);

  final NativeIncomingController<WebSocketMessage> messages;
  final Set<BinaryPayloadLease> _leases = <BinaryPayloadLease>{};
  Future<void>? task;

  void track(BinaryPayloadLease lease) {
    if (lease.isClosed) return;
    _leases.add(lease);
    (lease as RuntimeNativeBinaryPayloadLease).onClose(() => _leases.remove(lease));
  }

  void closeLeases() {
    for (final lease in _leases.toList()) {
      lease.close();
    }
    _leases.clear();
  }
}

final class _ActiveWebTransportSession {
  _ActiveWebTransportSession(
    this.sessionId,
    this.datagrams,
    this.streams,
    this.unidirectional,
    this.bidirectional,
  );

  final int sessionId;
  final NativeIncomingController<BinaryPayloadLease> datagrams;
  final NativeIncomingController<BinaryPayloadLease> streams;
  final StreamController<WebTransportReceiveStream> unidirectional;
  final StreamController<WebTransportBidirectionalStream> bidirectional;
  final Map<int, _ActiveWebTransportStream> persistentStreams = <int, _ActiveWebTransportStream>{};
  final Set<BinaryPayloadLease> _leases = <BinaryPayloadLease>{};
  Future<void>? task;

  void track(BinaryPayloadLease lease) {
    if (lease.isClosed) return;
    _leases.add(lease);
    (lease as RuntimeNativeBinaryPayloadLease).onClose(() => _leases.remove(lease));
  }

  void closeLeases() {
    for (final lease in _leases.toList()) {
      lease.close();
    }
    _leases.clear();
  }

  Future<void> close() async {
    datagrams.dispose();
    streams.dispose();
    unawaited(unidirectional.close());
    unawaited(bidirectional.close());
    for (final stream in persistentStreams.values) {
      stream.chunks.dispose();
    }
  }
}

final class _ActiveWebTransportStream {
  _ActiveWebTransportStream({
    required this.id,
    required this.kind,
    required this.session,
    required this.chunks,
    required this.receive,
    required this.send,
  });

  final int id;
  final int kind;
  bool compatibilityReceive = false;
  final _ActiveWebTransportSession session;
  final NativeIncomingController<BinaryPayloadLease> chunks;
  final WebTransportReceiveStream receive;
  final WebTransportSendStream send;
  Future<void> _sendTail = Future<void>.value();

  var _pendingSends = 0;
  var _pendingBytes = 0;

  Future<void> enqueueSend(Future<void> Function() action, {int bytes = 0}) {
    if (_pendingSends >= 32 || bytes > 8 * 1024 * 1024 - _pendingBytes) {
      return Future<void>.error(StateError('WebTransport outgoing queue limit exceeded.'));
    }
    _pendingSends++;
    _pendingBytes += bytes;
    final completer = Completer<void>();
    _sendTail = _sendTail.then(
      (_) async {
        try {
          await action();
          completer.complete();
        } catch (error, stackTrace) {
          completer.completeError(error, stackTrace);
        } finally {
          _pendingSends--;
          _pendingBytes -= bytes;
        }
      },
      onError: (_) async {
        try {
          await action();
          completer.complete();
        } catch (error, stackTrace) {
          completer.completeError(error, stackTrace);
        } finally {
          _pendingSends--;
          _pendingBytes -= bytes;
        }
      },
    );
    return completer.future;
  }
}
