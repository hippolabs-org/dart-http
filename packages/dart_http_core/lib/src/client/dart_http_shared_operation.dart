import 'dart:typed_data';

import 'dart_http_client.dart';
import 'dart_http_client_operation.dart';
import 'dart_http_client_transport.dart';
import 'http_body_codec.dart';
import '../http/multipart_form_data.dart';

/// A reusable encoder and schema identity for a request value.
final class DartHttpClientValueCodec<T> {
  const DartHttpClientValueCodec({this.schemaId, this.encoder});

  final String? schemaId;
  final Object? Function(T value)? encoder;

  DartHttpClientRequestValue<T> bind(T value) =>
      DartHttpClientRequestValue<T>(schemaId: schemaId, value: value, encoder: encoder);
}

/// A reusable encoder, content type and schema identity for a request body.
final class DartHttpClientBodyCodec<T> {
  const DartHttpClientBodyCodec({
    required this.contentType,
    this.schemaId,
    this.encoder,
    this.encodeJsonBytes,
    this.bodyEncoder,
  }) : assert(bodyEncoder == null || (encoder == null && encodeJsonBytes == null));
  final HttpBodyEncoder<T>? bodyEncoder;

  /// Compatibility hook for previously generated JSON writers.
  final List<int> Function(T)? encodeJsonBytes;

  final String contentType;
  final String? schemaId;
  final Object? Function(T value)? encoder;

  DartHttpClientRequestBody<T> bind(T value) => DartHttpClientRequestBody<T>(
    contentType: contentType,
    schemaId: schemaId,
    value: value,
    encoder: encoder,
    encodeJsonBytes: encodeJsonBytes,
    bodyEncoder: bodyEncoder,
  );
}

/// Immutable HTTP endpoint metadata and codecs, shared by every invocation.
///
/// Codecs and errors describe the endpoint; request values and lifecycle never
/// live here. Generic arguments follow [DartHttpClientInvocation].
final class DartHttpClientEndpoint<R, P, Q, H, B> {
  /// For generated code with compile-time constant error lists only.
  const DartHttpClientEndpoint.generated({
    required this.info,
    required this.success,
    this.errors = const <DartHttpClientErrorSpec>[],
    this.params,
    this.query,
    this.headers,
    this.body,
  });

  DartHttpClientEndpoint({
    required this.info,
    required this.success,
    List<DartHttpClientErrorSpec> errors = const [],
    this.params,
    this.query,
    this.headers,
    this.body,
  }) : errors = List<DartHttpClientErrorSpec>.unmodifiable(errors);

  final DartHttpClientOperationInfo info;
  final DartHttpClientResponseSpec<R> success;
  final List<DartHttpClientErrorSpec> errors;
  final DartHttpClientValueCodec<P>? params;
  final DartHttpClientValueCodec<Q>? query;
  final DartHttpClientValueCodec<H>? headers;
  final DartHttpClientBodyCodec<B>? body;

  /// Binds per-request values. Generated operation signatures enforce which
  /// values are required; a missing nonnullable value also fails its cast here.
  DartHttpClientInvocation<R, P, Q, H, B> bind({
    P? params,
    Q? query,
    H? headers,
    B? body,
    Future<void>? abortTrigger,
    Duration? timeout,
    void Function(DartHttpMultipartUploadProgress progress)? onUploadProgress,
  }) {
    final method = info.method;
    if (method == null || info.kind != DartHttpClientOperationKind.http) {
      throw StateError('An HTTP endpoint requires HTTP metadata and a method.');
    }
    return DartHttpClientInvocation<R, P, Q, H, B>(
      method: method,
      pathTemplate: info.pathTemplate,
      success: success,
      errors: errors,
      params: this.params?.bind(params as P),
      query: this.query?.bind(query as Q),
      headers: this.headers?.bind(headers as H),
      body: this.body?.bind(body as B),
      abortTrigger: abortTrigger,
      timeout: timeout,
      onMultipartUploadProgress: onUploadProgress,
    );
  }
}

/// Immutable metadata and request codecs for a realtime connection.
final class DartHttpClientConnectionEndpoint<P, Q, H> {
  const DartHttpClientConnectionEndpoint({
    required this.info,
    this.params,
    this.query,
    this.headers,
  });

  final DartHttpClientOperationInfo info;
  final DartHttpClientValueCodec<P>? params;
  final DartHttpClientValueCodec<Q>? query;
  final DartHttpClientValueCodec<H>? headers;

  DartHttpClientWebSocketInvocation<P, Q, H> webSocket({
    P? params,
    Q? query,
    H? headers,
    List<String> protocols = const [],
  }) {
    if (info.kind != DartHttpClientOperationKind.webSocket) {
      throw StateError('Expected WebSocket endpoint metadata.');
    }
    return DartHttpClientWebSocketInvocation<P, Q, H>(
      pathTemplate: info.pathTemplate,
      params: this.params?.bind(params as P),
      query: this.query?.bind(query as Q),
      headers: this.headers?.bind(headers as H),
      protocols: protocols,
    );
  }

  DartHttpClientWebTransportInvocation<P, Q, H> webTransport({P? params, Q? query, H? headers}) {
    if (info.kind != DartHttpClientOperationKind.webTransport) {
      throw StateError('Expected WebTransport endpoint metadata.');
    }
    return DartHttpClientWebTransportInvocation<P, Q, H>(
      pathTemplate: info.pathTemplate,
      params: this.params?.bind(params as P),
      query: this.query?.bind(query as Q),
      headers: this.headers?.bind(headers as H),
    );
  }
}

abstract base class _HttpOperation<R, P, Q, H, B, E extends DartHttpClientError> {
  const _HttpOperation({required this._client, required this._endpoint, required this._unexpected});
  final DartHttpUnexpectedErrorFactory<E> _unexpected;

  final DartHttpClientBase _client;
  final DartHttpClientEndpoint<R, P, Q, H, B> _endpoint;

  DartHttpClientOperationInfo get info => _endpoint.info;

  Future<DartHttpResponse<R, E>> _send({
    P? params,
    Q? query,
    H? headers,
    B? body,
    Future<void>? abortTrigger,
    Duration? timeout,
    void Function(DartHttpMultipartUploadProgress progress)? onUploadProgress,
  }) => _client.invokeTyped<R, P, Q, H, B, E>(
    _endpoint.bind(
      params: params,
      query: query,
      headers: headers,
      body: body,
      abortTrigger: abortTrigger,
      timeout: timeout,
      onUploadProgress: onUploadProgress,
    ),
    unexpected: _unexpected,
  );

  Future<DartHttpStreamedResponse<E>> _stream({
    P? params,
    Q? query,
    H? headers,
    B? body,
    Future<void>? abortTrigger,
    Duration? timeout,
  }) => _client.invokeStreamTyped<P, Q, H, B, E>(
    _endpoint.bind(
      params: params,
      query: query,
      headers: headers,
      body: body,
      abortTrigger: abortTrigger,
      timeout: timeout,
    ),
    unexpected: _unexpected,
  );
}

/// Shared Json operation with no payload arguments.
final class DartHttpJsonOperation<R> extends DartHttpTypedJsonOperation<R, DartHttpClientError> {
  const DartHttpJsonOperation({required super.client, required super.endpoint})
    : super(unexpected: DartHttpClientError.unexpected);
}

final class DartHttpTypedJsonOperation<R, E extends DartHttpClientError>
    extends _HttpOperation<R, Never, Never, Never, Never, E> {
  const DartHttpTypedJsonOperation({
    required super.client,
    required super.endpoint,
    required super.unexpected,
  });

  Future<DartHttpResponse<R, E>> call({Future<void>? abortTrigger, Duration? timeout}) =>
      _send(abortTrigger: abortTrigger, timeout: timeout);

  DartHttpClientRequestHandle<DartHttpResponse<R, E>> start({Duration? timeout}) =>
      startDartHttpClientRequest<DartHttpResponse<R, E>>(
        info: info,
        timeout: timeout,
        run: (abortTrigger) => call(abortTrigger: abortTrigger, timeout: timeout),
      );
}

/// Shared Json operation with body arguments.
final class DartHttpJsonBodyOperation<B, R>
    extends DartHttpTypedJsonBodyOperation<B, R, DartHttpClientError> {
  const DartHttpJsonBodyOperation({required super.client, required super.endpoint})
    : super(unexpected: DartHttpClientError.unexpected);
}

final class DartHttpTypedJsonBodyOperation<B, R, E extends DartHttpClientError>
    extends _HttpOperation<R, Never, Never, Never, B, E> {
  const DartHttpTypedJsonBodyOperation({
    required super.client,
    required super.endpoint,
    required super.unexpected,
  });

  Future<DartHttpResponse<R, E>> call({
    required B body,
    Future<void>? abortTrigger,
    Duration? timeout,
  }) => _send(body: body, abortTrigger: abortTrigger, timeout: timeout);

  DartHttpClientRequestHandle<DartHttpResponse<R, E>> start({required B body, Duration? timeout}) =>
      startDartHttpClientRequest<DartHttpResponse<R, E>>(
        info: info,
        timeout: timeout,
        run: (abortTrigger) => call(body: body, abortTrigger: abortTrigger, timeout: timeout),
      );
}

/// Shared Json operation with query arguments.
final class DartHttpJsonQueryOperation<Q, R>
    extends DartHttpTypedJsonQueryOperation<Q, R, DartHttpClientError> {
  const DartHttpJsonQueryOperation({required super.client, required super.endpoint})
    : super(unexpected: DartHttpClientError.unexpected);
}

final class DartHttpTypedJsonQueryOperation<Q, R, E extends DartHttpClientError>
    extends _HttpOperation<R, Never, Q?, Never, Never, E> {
  const DartHttpTypedJsonQueryOperation({
    required super.client,
    required super.endpoint,
    required super.unexpected,
  });

  Future<DartHttpResponse<R, E>> call({Q? query, Future<void>? abortTrigger, Duration? timeout}) =>
      _send(query: query, abortTrigger: abortTrigger, timeout: timeout);

  DartHttpClientRequestHandle<DartHttpResponse<R, E>> start({Q? query, Duration? timeout}) =>
      startDartHttpClientRequest<DartHttpResponse<R, E>>(
        info: info,
        timeout: timeout,
        run: (abortTrigger) => call(query: query, abortTrigger: abortTrigger, timeout: timeout),
      );
}

/// Shared MultipartJson operation with body arguments.
final class DartHttpMultipartJsonBodyOperation<B, R>
    extends DartHttpTypedMultipartJsonBodyOperation<B, R, DartHttpClientError> {
  const DartHttpMultipartJsonBodyOperation({required super.client, required super.endpoint})
    : super(unexpected: DartHttpClientError.unexpected);
}

final class DartHttpTypedMultipartJsonBodyOperation<B, R, E extends DartHttpClientError>
    extends _HttpOperation<R, Never, Never, Never, B, E> {
  const DartHttpTypedMultipartJsonBodyOperation({
    required super.client,
    required super.endpoint,
    required super.unexpected,
  });

  Future<DartHttpResponse<R, E>> call({
    required B body,
    Future<void>? abortTrigger,
    Duration? timeout,
    void Function(DartHttpMultipartUploadProgress progress)? onUploadProgress,
  }) => _send(
    body: body,
    abortTrigger: abortTrigger,
    timeout: timeout,
    onUploadProgress: onUploadProgress,
  );

  DartHttpClientRequestHandle<DartHttpResponse<R, E>> start({
    required B body,
    Duration? timeout,
    void Function(DartHttpMultipartUploadProgress progress)? onUploadProgress,
  }) => startDartHttpClientRequest<DartHttpResponse<R, E>>(
    info: info,
    timeout: timeout,
    run: (abortTrigger) => call(
      body: body,
      abortTrigger: abortTrigger,
      timeout: timeout,
      onUploadProgress: onUploadProgress,
    ),
  );
}

/// Shared Binary operation with no payload arguments.
final class DartHttpBinaryOperation extends DartHttpTypedBinaryOperation<DartHttpClientError> {
  const DartHttpBinaryOperation({required super.client, required super.endpoint})
    : super(unexpected: DartHttpClientError.unexpected);
}

final class DartHttpTypedBinaryOperation<E extends DartHttpClientError>
    extends _HttpOperation<Uint8List, Never, Never, Never, Never, E> {
  const DartHttpTypedBinaryOperation({
    required super.client,
    required super.endpoint,
    required super.unexpected,
  });

  Future<DartHttpResponse<Uint8List, E>> call({Future<void>? abortTrigger, Duration? timeout}) =>
      _send(abortTrigger: abortTrigger, timeout: timeout);

  DartHttpClientRequestHandle<DartHttpResponse<Uint8List, E>> start({Duration? timeout}) =>
      startDartHttpClientRequest<DartHttpResponse<Uint8List, E>>(
        info: info,
        timeout: timeout,
        run: (abortTrigger) => call(abortTrigger: abortTrigger, timeout: timeout),
      );

  Future<DartHttpStreamedResponse<E>> stream({Future<void>? abortTrigger, Duration? timeout}) =>
      _stream(abortTrigger: abortTrigger, timeout: timeout);
}

/// Shared Binary operation with body arguments.
final class DartHttpBinaryBodyOperation<B>
    extends DartHttpTypedBinaryBodyOperation<B, DartHttpClientError> {
  const DartHttpBinaryBodyOperation({required super.client, required super.endpoint})
    : super(unexpected: DartHttpClientError.unexpected);
}

final class DartHttpTypedBinaryBodyOperation<B, E extends DartHttpClientError>
    extends _HttpOperation<Uint8List, Never, Never, Never, B, E> {
  const DartHttpTypedBinaryBodyOperation({
    required super.client,
    required super.endpoint,
    required super.unexpected,
  });

  Future<DartHttpResponse<Uint8List, E>> call({
    required B body,
    Future<void>? abortTrigger,
    Duration? timeout,
  }) => _send(body: body, abortTrigger: abortTrigger, timeout: timeout);

  DartHttpClientRequestHandle<DartHttpResponse<Uint8List, E>> start({
    required B body,
    Duration? timeout,
  }) => startDartHttpClientRequest<DartHttpResponse<Uint8List, E>>(
    info: info,
    timeout: timeout,
    run: (abortTrigger) => call(body: body, abortTrigger: abortTrigger, timeout: timeout),
  );

  Future<DartHttpStreamedResponse<E>> stream({
    required B body,
    Future<void>? abortTrigger,
    Duration? timeout,
  }) => _stream(body: body, abortTrigger: abortTrigger, timeout: timeout);
}

/// Shared Binary operation with query arguments.
final class DartHttpBinaryQueryOperation<Q>
    extends DartHttpTypedBinaryQueryOperation<Q, DartHttpClientError> {
  const DartHttpBinaryQueryOperation({required super.client, required super.endpoint})
    : super(unexpected: DartHttpClientError.unexpected);
}

final class DartHttpTypedBinaryQueryOperation<Q, E extends DartHttpClientError>
    extends _HttpOperation<Uint8List, Never, Q?, Never, Never, E> {
  const DartHttpTypedBinaryQueryOperation({
    required super.client,
    required super.endpoint,
    required super.unexpected,
  });

  Future<DartHttpResponse<Uint8List, E>> call({
    Q? query,
    Future<void>? abortTrigger,
    Duration? timeout,
  }) => _send(query: query, abortTrigger: abortTrigger, timeout: timeout);

  DartHttpClientRequestHandle<DartHttpResponse<Uint8List, E>> start({
    Q? query,
    Duration? timeout,
  }) => startDartHttpClientRequest<DartHttpResponse<Uint8List, E>>(
    info: info,
    timeout: timeout,
    run: (abortTrigger) => call(query: query, abortTrigger: abortTrigger, timeout: timeout),
  );

  Future<DartHttpStreamedResponse<E>> stream({
    Q? query,
    Future<void>? abortTrigger,
    Duration? timeout,
  }) => _stream(query: query, abortTrigger: abortTrigger, timeout: timeout);
}

/// Shared Sse operation with no payload arguments.
final class DartHttpSseOperation extends DartHttpTypedSseOperation<DartHttpClientError> {
  const DartHttpSseOperation({required super.client, required super.endpoint})
    : super(unexpected: DartHttpClientError.unexpected);
}

final class DartHttpTypedSseOperation<E extends DartHttpClientError>
    extends _HttpOperation<Object?, Never, Never, Never, Never, E> {
  const DartHttpTypedSseOperation({
    required super.client,
    required super.endpoint,
    required super.unexpected,
  });

  Future<DartHttpStreamedResponse<E>> call({Future<void>? abortTrigger, Duration? timeout}) =>
      _stream(abortTrigger: abortTrigger, timeout: timeout);

  DartHttpClientRequestHandle<DartHttpStreamedResponse<E>> start({Duration? timeout}) =>
      startDartHttpClientRequest<DartHttpStreamedResponse<E>>(
        info: info,
        timeout: timeout,
        run: (abortTrigger) => call(abortTrigger: abortTrigger, timeout: timeout),
      );
}

/// Shared Sse operation with body arguments.
final class DartHttpSseBodyOperation<B>
    extends DartHttpTypedSseBodyOperation<B, DartHttpClientError> {
  const DartHttpSseBodyOperation({required super.client, required super.endpoint})
    : super(unexpected: DartHttpClientError.unexpected);
}

final class DartHttpTypedSseBodyOperation<B, E extends DartHttpClientError>
    extends _HttpOperation<Object?, Never, Never, Never, B, E> {
  const DartHttpTypedSseBodyOperation({
    required super.client,
    required super.endpoint,
    required super.unexpected,
  });

  Future<DartHttpStreamedResponse<E>> call({
    required B body,
    Future<void>? abortTrigger,
    Duration? timeout,
  }) => _stream(body: body, abortTrigger: abortTrigger, timeout: timeout);

  DartHttpClientRequestHandle<DartHttpStreamedResponse<E>> start({
    required B body,
    Duration? timeout,
  }) => startDartHttpClientRequest<DartHttpStreamedResponse<E>>(
    info: info,
    timeout: timeout,
    run: (abortTrigger) => call(body: body, abortTrigger: abortTrigger, timeout: timeout),
  );
}

/// Shared Sse operation with query arguments.
final class DartHttpSseQueryOperation<Q>
    extends DartHttpTypedSseQueryOperation<Q, DartHttpClientError> {
  const DartHttpSseQueryOperation({required super.client, required super.endpoint})
    : super(unexpected: DartHttpClientError.unexpected);
}

final class DartHttpTypedSseQueryOperation<Q, E extends DartHttpClientError>
    extends _HttpOperation<Object?, Never, Q?, Never, Never, E> {
  const DartHttpTypedSseQueryOperation({
    required super.client,
    required super.endpoint,
    required super.unexpected,
  });

  Future<DartHttpStreamedResponse<E>> call({
    Q? query,
    Future<void>? abortTrigger,
    Duration? timeout,
  }) => _stream(query: query, abortTrigger: abortTrigger, timeout: timeout);

  DartHttpClientRequestHandle<DartHttpStreamedResponse<E>> start({Q? query, Duration? timeout}) =>
      startDartHttpClientRequest<DartHttpStreamedResponse<E>>(
        info: info,
        timeout: timeout,
        run: (abortTrigger) => call(query: query, abortTrigger: abortTrigger, timeout: timeout),
      );
}

/// Shared WebSocket operation with an optional typed query.
final class DartHttpWebSocketQueryOperation<Q> {
  const DartHttpWebSocketQueryOperation({required this._client, required this._endpoint});

  final DartHttpClientBase _client;
  final DartHttpClientConnectionEndpoint<Never, Q?, Never> _endpoint;
  DartHttpClientOperationInfo get info => _endpoint.info;

  Future<DartHttpClientWebSocket> connect({Q? query, List<String> protocols = const []}) => _client
      .connectWebSocket<Never, Q?, Never>(_endpoint.webSocket(query: query, protocols: protocols));
}

/// Shared WebTransport operation without payload arguments.
final class DartHttpWebTransportOperation {
  const DartHttpWebTransportOperation({required this._client, required this._endpoint});

  final DartHttpClientBase _client;
  final DartHttpClientConnectionEndpoint<Never, Never, Never> _endpoint;
  DartHttpClientOperationInfo get info => _endpoint.info;

  Future<DartHttpClientWebTransportSession> connect() =>
      _client.connectWebTransport<Never, Never, Never>(_endpoint.webTransport());
}

/// Direct UTF-8 literal for generated closed, fieldless JSON object schemas.
List<int> encodeEmptyJsonObject(Object? _) => const <int>[123, 125];
