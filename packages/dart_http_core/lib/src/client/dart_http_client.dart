import 'dart:async';
import 'dart:convert';
import 'dart:typed_data';

import '../http.dart';
import 'dart_http_client_transport.dart';
import 'http_body_codec.dart';

/// A successful HTTP status whose body violated the expected response schema.
/// Keep the cause available for diagnostics without rendering the wire payload.
final class DartHttpDecodingException extends FormatException {
  DartHttpDecodingException(this.response, this.cause)
    : super('Invalid HTTP ${response.status} response payload.');
  final DartHttpClientResponse response;
  final Object cause;
}

/// Failure before a complete HTTP response was received.
final class DartHttpTransportException implements Exception {
  const DartHttpTransportException(this.cause);
  final Object cause;
  @override
  String toString() => 'HTTP transport failed (${cause.runtimeType})';
}

final class DartHttpCanceledException implements Exception {
  const DartHttpCanceledException();
  @override
  String toString() => 'HTTP request canceled';
}

/// Base class that typed HTTP clients extend.
abstract base class DartHttpClientBase {
  const DartHttpClientBase({
    required this.baseUri,
    required this.transport,
    this.webSocketTransport,
    this.webTransportTransport,
    this.defaultHeaders = const <String, String>{},
  });

  /// Maximum retained bytes for a failed download. Successful bodies stay streamed.
  int get maxStreamErrorBytes => 1024 * 1024;

  final Uri baseUri;
  final HttpClientTransport transport;
  final DartHttpClientWebSocketTransport? webSocketTransport;
  final DartHttpClientWebTransportTransport? webTransportTransport;
  final Map<String, String> defaultHeaders;

  Future<DartHttpClientResponseObject<TResponse>> invoke<
    TResponse,
    TParams,
    TQuery,
    THeaders,
    TBody
  >(DartHttpClientInvocation<TResponse, TParams, TQuery, THeaders, TBody> invocation) =>
      invokeTyped<TResponse, TParams, TQuery, THeaders, TBody, DartHttpClientError>(
        invocation,
        unexpected: DartHttpClientError.unexpected,
      );

  Future<DartHttpResponse<TResponse, E>>
  invokeTyped<TResponse, TParams, TQuery, THeaders, TBody, E extends DartHttpClientError>(
    DartHttpClientInvocation<TResponse, TParams, TQuery, THeaders, TBody> invocation, {
    required DartHttpUnexpectedErrorFactory<E> unexpected,
  }) async {
    final deadline = _InvocationAbort(
      abortTrigger: invocation.abortTrigger,
      timeout: invocation.timeout,
    );
    try {
      return await _invokeBuffered(invocation, deadline, unexpected);
    } finally {
      // The response is fully buffered: a later timeout must neither fire nor
      // keep the request and its body buffers reachable.
      deadline.dispose();
    }
  }

  Future<DartHttpResponse<TResponse, E>>
  _invokeBuffered<TResponse, TParams, TQuery, THeaders, TBody, E extends DartHttpClientError>(
    DartHttpClientInvocation<TResponse, TParams, TQuery, THeaders, TBody> invocation,
    _InvocationAbort deadline,
    DartHttpUnexpectedErrorFactory<E> unexpected,
  ) async {
    final request = _buildClientRequest(invocation, abortTrigger: deadline.trigger);
    final DartHttpClientResponse response;
    try {
      response = await transport.send(request);
    } catch (error, stack) {
      deadline.fail(error, stack);
    }
    deadline.check();
    if (response.status == invocation.success.status) {
      return DartHttpResponse<TResponse, E>(
        status: response.status,
        contentType: response.contentType,
        headers: response.headers,
        rawBodyBytes: response.bodyBytes,
        data: _decodeSuccess<TResponse>(response, invocation.success),
      );
    }

    final (failure, reason) = _decodeFailure(response, invocation.errors, unexpected);
    return DartHttpResponse<TResponse, E>(
      status: response.status,
      contentType: response.contentType,
      headers: response.headers,
      rawBodyBytes: response.bodyBytes,
      error: failure,
      unexpectedReason: reason,
    );
  }

  Future<DartHttpClientStreamedResponseObject> invokeStream<TParams, TQuery, THeaders, TBody>(
    DartHttpClientInvocation<Object?, TParams, TQuery, THeaders, TBody> invocation,
  ) => invokeStreamTyped<TParams, TQuery, THeaders, TBody, DartHttpClientError>(
    invocation,
    unexpected: DartHttpClientError.unexpected,
  );

  Future<DartHttpStreamedResponse<E>>
  invokeStreamTyped<TParams, TQuery, THeaders, TBody, E extends DartHttpClientError>(
    DartHttpClientInvocation<Object?, TParams, TQuery, THeaders, TBody> invocation, {
    required DartHttpUnexpectedErrorFactory<E> unexpected,
  }) async {
    final deadline = _InvocationAbort(
      abortTrigger: invocation.abortTrigger,
      timeout: invocation.timeout,
    );
    final DartHttpClientStreamedResponse response;
    try {
      final request = _buildClientRequest(
        invocation,
        abortTrigger: deadline.trigger,
        responseMode: invocation.success.responseMode,
      );
      try {
        response = await transport.sendStream(request);
      } catch (error, stack) {
        deadline.fail(error, stack);
      }
    } on Object {
      deadline.dispose();
      rethrow;
    }
    if (response.status == invocation.success.status) {
      return DartHttpStreamedResponse<E>(
        status: response.status,
        contentType: response.contentType,
        headers: response.headers,
        bodyStream: deadline.guardBody(response.bodyStream),
      );
    }

    final Uint8List bodyBytes;
    final bool truncated;
    try {
      (bodyBytes, truncated) = await _collectStreamBytes(
        deadline.guardBody(response.bodyStream),
        maxStreamErrorBytes,
      );
    } finally {
      deadline.dispose();
    }
    final bufferedResponse = DartHttpClientResponse(
      status: response.status,
      contentType: response.contentType,
      headers: response.headers,
      bodyBytes: bodyBytes,
    );
    final (failure, reason) = _decodeFailure(
      bufferedResponse,
      invocation.errors,
      unexpected,
      truncated: truncated,
    );
    return DartHttpStreamedResponse<E>(
      status: response.status,
      contentType: response.contentType,
      headers: response.headers,
      bodyStream: const Stream<List<int>>.empty(),
      error: failure,
      unexpectedReason: reason,
    );
  }

  Future<DartHttpClientWebSocket> connectWebSocket<TParams, TQuery, THeaders>(
    DartHttpClientWebSocketInvocation<TParams, TQuery, THeaders> invocation,
  ) {
    final transport = webSocketTransport;
    if (transport == null) {
      throw StateError('No DartHttpClientWebSocketTransport configured for this client.');
    }

    final httpUri = _buildUri(
      invocation.pathTemplate,
      params: invocation.params,
      query: invocation.query,
    );
    return transport.connect(
      DartHttpClientWebSocketRequest(
        uri: _webSocketUri(httpUri),
        headers: _buildHeaders<THeaders, Never>(
          headers: invocation.headers,
          body: null,
          encodedBody: null,
        ),
        protocols: invocation.protocols,
      ),
    );
  }

  Future<DartHttpClientWebTransportSession> connectWebTransport<TParams, TQuery, THeaders>(
    DartHttpClientWebTransportInvocation<TParams, TQuery, THeaders> invocation,
  ) {
    final transport = webTransportTransport;
    if (transport == null) {
      throw StateError('No DartHttpClientWebTransportTransport configured for this client.');
    }

    final httpUri = _buildUri(
      invocation.pathTemplate,
      params: invocation.params,
      query: invocation.query,
    );
    return transport.connect(
      DartHttpClientWebTransportRequest(
        uri: _httpsUri(httpUri),
        headers: _buildHeaders<THeaders, Never>(
          headers: invocation.headers,
          body: null,
          encodedBody: null,
        ),
      ),
    );
  }

  DartHttpClientRequest _buildClientRequest<TResponse, TParams, TQuery, THeaders, TBody>(
    DartHttpClientInvocation<TResponse, TParams, TQuery, THeaders, TBody> invocation, {
    required Future<void>? abortTrigger,
    DartHttpClientResponseMode responseMode = DartHttpClientResponseMode.buffered,
  }) {
    final encodedBody = _encodeRequestBody(body: invocation.body);
    return DartHttpClientRequest(
      method: invocation.method,
      uri: _buildUri(invocation.pathTemplate, params: invocation.params, query: invocation.query),
      headers: _buildHeaders(
        headers: invocation.headers,
        body: invocation.body,
        encodedBody: encodedBody,
      ),
      body: encodedBody?.body,
      bodyBytes: encodedBody?.bodyBytes,
      bodyStream: encodedBody?.bodyStream,
      bodyStreamLength: encodedBody?.bodyStreamLength,
      abortTrigger: abortTrigger,
      onUploadProgress:
          invocation.onMultipartUploadProgress == null ||
              !HttpMediaType(invocation.body?.contentType ?? '').isMultipart
          ? null
          : (progress) => invocation.onMultipartUploadProgress!(
              DartHttpMultipartUploadProgress(
                bytesSent: progress.bytes,
                totalBytes: progress.totalBytes,
                measurement: progress.measurement,
              ),
            ),
      responseMode: responseMode,
    );
  }

  Uri _buildUri<TParams, TQuery>(
    String pathTemplate, {
    required DartHttpClientRequestValue<TParams>? params,
    required DartHttpClientRequestValue<TQuery>? query,
  }) {
    final resolvedPath = _joinPaths(
      baseUri.path,
      _resolvePathTemplate(pathTemplate, params: params),
    );
    final queryParametersAll = query == null
        ? const <String, List<String>>{}
        : _normalizeQueryValues(_encodeObject(query));

    return baseUri.replace(
      path: resolvedPath,
      query: queryParametersAll.isEmpty ? null : _encodeQueryString(queryParametersAll),
    );
  }

  Map<String, String> _buildHeaders<THeaders, TBody>({
    required DartHttpClientRequestValue<THeaders>? headers,
    required DartHttpClientRequestBody<TBody>? body,
    required _EncodedClientRequestBody? encodedBody,
  }) {
    final builtHeaders = <String, String>{
      ...defaultHeaders,
      if (headers != null) ..._normalizeHeaderValues(_encodeObject(headers)),
    };

    if (body case final body? when body.value != null) {
      builtHeaders.putIfAbsent('content-type', () => encodedBody?.contentType ?? body.contentType);
    }

    return builtHeaders;
  }

  _EncodedClientRequestBody? _encodeRequestBody<TBody>({
    required DartHttpClientRequestBody<TBody>? body,
  }) {
    if (body == null || body.value == null) {
      return null;
    }

    final contentType = body.contentType;
    if (body.bodyEncoder case final encoder?) {
      return _EncodedClientRequestBody(
        contentType: contentType,
        bodyBytes: encoder.encode(body.value),
      );
    }
    final mediaType = HttpMediaType(contentType);
    if (mediaType.isJson) {
      // Select the writer before building the generic map representation.
      final writer = body.encodeJsonBytes;
      return _EncodedClientRequestBody(
        contentType: contentType,
        bodyBytes: writer == null ? _jsonEncoder.encode(body.encode()) : writer(body.value),
      );
    }
    final encodedBody = body.encode();

    if (mediaType.isText) {
      return _EncodedClientRequestBody(
        contentType: body.contentType,
        body: encodedBody?.toString() ?? '',
      );
    }

    if (mediaType.isForm) {
      if (encodedBody is! Map) {
        throw StateError('Expected a Map for an application/x-www-form-urlencoded request body.');
      }
      return _EncodedClientRequestBody(
        contentType: body.contentType,
        body: encodedBody.entries
            .map(
              (entry) =>
                  '${Uri.encodeQueryComponent(entry.key.toString())}='
                  '${Uri.encodeQueryComponent(entry.value.toString())}',
            )
            .join('&'),
      );
    }

    if (mediaType.isMultipart) {
      final form = encodedBody is MultipartFormData
          ? encodedBody
          : throw StateError('Expected MultipartFormData for multipart request body.');
      final encoded = _encodeMultipartFormData(form);
      return _EncodedClientRequestBody(
        contentType: 'multipart/form-data; boundary=${encoded.boundary}',
        bodyStream: encoded.bodyStream,
        bodyStreamLength: encoded.bodyStreamLength,
      );
    }

    if (encodedBody is List<int> && mediaType.isBinary) {
      return _EncodedClientRequestBody(contentType: contentType, bodyBytes: encodedBody);
    }
    return _EncodedClientRequestBody(contentType: body.contentType, body: encodedBody?.toString());
  }

  T _decodeSuccess<T>(DartHttpClientResponse response, DartHttpClientResponseSpec<T> success) {
    try {
      return _decodeResponse<T>(response, success: success);
    } catch (error, stack) {
      if (!_isPayloadFailure(error)) rethrow;
      Error.throwWithStackTrace(DartHttpDecodingException(response, error), stack);
    }
  }

  // Generated model decoders use casts, parsing, enum lookup and validation.
  bool _isPayloadFailure(Object error) =>
      error is Exception || error is TypeError || error is ArgumentError || error is StateError;

  T _decodeResponse<T>(
    DartHttpClientResponse response, {
    required DartHttpClientResponseSpec<T> success,
  }) {
    success.validateContentType(response.contentType);
    if (success.bodyDecoder case final decoder?) {
      return decoder.decode(response.bodyBytes);
    }
    final mediaType = HttpMediaType(success.contentType);
    if (mediaType.isJson) {
      final decoded = _jsonDecoder.decode(response.bodyBytes);
      if (success.decoder case final decoder?) {
        return decoder(decoded);
      }
      return decoded as T;
    }

    if (mediaType.isText) {
      return response.body as T;
    }

    if (mediaType.isBinary) {
      return response.bodyBytes as T;
    }

    if (success.decoder case final decoder?) {
      return decoder(response.body);
    }

    return response.body as T;
  }

  (E, DartHttpUnexpectedReason?) _decodeFailure<E extends DartHttpClientError>(
    DartHttpClientResponse response,
    List<DartHttpClientErrorSpec> specs,
    DartHttpUnexpectedErrorFactory<E> unexpected, {
    bool truncated = false,
  }) {
    Object? body;
    (E, DartHttpUnexpectedReason) fallback(DartHttpUnexpectedReason reason) =>
        (unexpected(response, body, reason == .malformed, truncated), reason);
    if (truncated) return fallback(.truncated);
    try {
      body = _decodeErrorBody(response);
    } on FormatException {
      return fallback(.malformed);
    }
    final json = body;
    final code = json is Map ? json['code'] : null;
    if (code is! String && json is Map && json.containsKey('code')) {
      return fallback(.malformed);
    }
    var knownStatus = false;
    DartHttpClientErrorSpec? match;
    for (final spec in specs) {
      if (spec.status != response.status) continue;
      knownStatus = true;
      if (spec.code == code) {
        match = spec;
        break;
      }
    }
    if (match == null) return fallback(knownStatus ? .unknownCode : .unknownStatus);
    final decode = match.decoder;
    try {
      final result = (decode ?? DartHttpClientError.documented)(response, body, match);
      return result is E ? (result, null) : fallback(.malformed);
    } catch (error) {
      if (!_isPayloadFailure(error)) rethrow;
      return fallback(.malformed);
    }
  }

  Object? _decodeErrorBody(DartHttpClientResponse response) {
    final bytes = response.bodyBytes;
    if (bytes.isEmpty) {
      return null;
    }
    final mediaType = HttpMediaType(response.contentType);
    if (mediaType.isJson) {
      return _jsonDecoder.decode(bytes);
    }
    if (mediaType.isText) {
      return response.body;
    }
    if (mediaType.isBinary) {
      return response.bodyBytes;
    }
    return response.body;
  }

  String _resolvePathTemplate<TParams>(
    String template, {
    required DartHttpClientRequestValue<TParams>? params,
  }) {
    if (params == null && !template.contains('<')) return template;
    final encodedParams = _normalizeScalarValues(_encodeObject(params));

    return template.replaceAllMapped(_pathParameterPattern, (match) {
      final name = match.group(1)!;
      final value = encodedParams[name];
      if (value == null) {
        throw StateError('Missing path parameter "$name" for template "$template".');
      }
      return Uri.encodeComponent(value);
    });
  }

  Map<String, Object?> _encodeObject<T>(DartHttpClientRequestValue<T>? value) {
    if (value == null || value.value == null) {
      return const <String, Object?>{};
    }

    final encoded = value.encode();
    if (encoded == null) {
      return const <String, Object?>{};
    }
    if (encoded is Map<String, Object?>) {
      return encoded;
    }
    if (encoded is Map) {
      return {for (final entry in encoded.entries) '${entry.key}': entry.value};
    }

    throw StateError(
      'Expected an encoded object map for schema "${value.schemaId}", '
      'but got ${encoded.runtimeType}.',
    );
  }

  Map<String, String> _normalizeHeaderValues(Map<String, Object?> values) {
    return {
      for (final entry in values.entries)
        if (entry.value case final value?) entry.key: _stringifyScalar(value),
    };
  }

  Map<String, String> _normalizeScalarValues(Map<String, Object?> values) {
    return {
      for (final entry in values.entries)
        if (entry.value case final value?) entry.key: _stringifyScalar(value),
    };
  }

  Map<String, List<String>> _normalizeQueryValues(Map<String, Object?> values) {
    final query = <String, List<String>>{};
    for (final entry in values.entries) {
      final value = entry.value;
      if (value == null) {
        continue;
      }

      query[entry.key] = switch (value) {
        String _ => [value],
        Iterable<Object?> _ => [
          for (final item in value)
            if (item != null) _stringifyScalar(item),
        ],
        _ => [_stringifyScalar(value)],
      };
    }
    return query;
  }

  String _stringifyScalar(Object value) => switch (value) {
    String _ => value,
    bool _ => value ? 'true' : 'false',
    _ => value.toString(),
  };

  String _encodeQueryString(Map<String, List<String>> values) {
    return values.entries
        .expand(
          (entry) => entry.value.map(
            (value) => '${Uri.encodeQueryComponent(entry.key)}=${Uri.encodeQueryComponent(value)}',
          ),
        )
        .join('&');
  }

  String _joinPaths(String left, String right) {
    final base = left.endsWith('/') ? left.substring(0, left.length - 1) : left;
    final suffix = right.startsWith('/') ? right : '/$right';
    if (base.isEmpty || base == '/') {
      return suffix;
    }
    return '$base$suffix';
  }

  Uri _webSocketUri(Uri uri) {
    return uri.replace(
      scheme: switch (uri.scheme) {
        'https' => 'wss',
        'http' => 'ws',
        final scheme when scheme == 'ws' || scheme == 'wss' => scheme,
        final scheme => throw ArgumentError.value(
          scheme,
          'baseUri.scheme',
          'Expected http, https, ws, or wss.',
        ),
      },
    );
  }

  Uri _httpsUri(Uri uri) {
    return uri.replace(
      scheme: switch (uri.scheme) {
        'https' => 'https',
        'http' => 'https',
        final scheme => throw ArgumentError.value(
          scheme,
          'baseUri.scheme',
          'Expected http or https.',
        ),
      },
    );
  }
}

final _pathParameterPattern = RegExp(r'<([^>]+)>');

final class _EncodedClientRequestBody {
  const _EncodedClientRequestBody({
    required this.contentType,
    this.body,
    this.bodyBytes,
    this.bodyStream,
    this.bodyStreamLength,
  });

  final String contentType;
  final String? body;
  final List<int>? bodyBytes;
  final Stream<List<int>>? bodyStream;
  final int? bodyStreamLength;
}

typedef _EncodedMultipartFormData = ({
  String boundary,
  Stream<List<int>> bodyStream,
  int? bodyStreamLength,
});

_EncodedMultipartFormData _encodeMultipartFormData(MultipartFormData form) {
  final boundary = 'dart-http-boundary-${DateTime.now().microsecondsSinceEpoch}';
  return (
    boundary: boundary,
    bodyStream: _streamMultipartFormData(form, boundary),
    bodyStreamLength: _multipartFormDataContentLength(form, boundary),
  );
}

Stream<List<int>> _streamMultipartFormData(MultipartFormData form, String boundary) async* {
  final newline = utf8.encode('\r\n');
  for (final field in form.fields) {
    yield ascii.encode('--$boundary\r\n');
    yield ascii.encode(
      'Content-Disposition: form-data; '
      'name="${_escapeMultipartHeaderValue(field.name)}"\r\n\r\n',
    );
    yield utf8.encode(field.value);
    yield newline;
  }

  for (final file in form.files) {
    yield ascii.encode('--$boundary\r\n');
    yield ascii.encode(
      'Content-Disposition: form-data; '
      'name="${_escapeMultipartHeaderValue(file.fieldName)}"',
    );
    if (file.filename case final filename?) {
      yield ascii.encode('; filename="${_escapeMultipartHeaderValue(filename)}"');
    }
    yield newline;
    if (file.contentType case final contentType?) {
      yield ascii.encode('Content-Type: $contentType\r\n');
    }
    yield newline;
    yield* file.openRead();
    yield newline;
  }

  yield ascii.encode('--$boundary--\r\n');
}

int? _multipartFormDataContentLength(MultipartFormData form, String boundary) {
  var length = 0;

  int byteLength(List<int> bytes) => bytes.length;
  int asciiLength(String value) => byteLength(ascii.encode(value));
  int utf8Length(String value) => byteLength(utf8.encode(value));

  for (final field in form.fields) {
    length += asciiLength('--$boundary\r\n');
    length += asciiLength(
      'Content-Disposition: form-data; '
      'name="${_escapeMultipartHeaderValue(field.name)}"\r\n\r\n',
    );
    length += utf8Length(field.value);
    length += asciiLength('\r\n');
  }

  for (final file in form.files) {
    final fileLength = knownMultipartFileLength(file);
    if (fileLength == null) {
      return null;
    }

    length += asciiLength('--$boundary\r\n');
    length += asciiLength(
      'Content-Disposition: form-data; '
      'name="${_escapeMultipartHeaderValue(file.fieldName)}"',
    );
    if (file.filename case final filename?) {
      length += asciiLength('; filename="${_escapeMultipartHeaderValue(filename)}"');
    }
    length += asciiLength('\r\n');
    if (file.contentType case final contentType?) {
      length += asciiLength('Content-Type: $contentType\r\n');
    }
    length += asciiLength('\r\n');
    length += fileLength;
    length += asciiLength('\r\n');
  }

  length += asciiLength('--$boundary--\r\n');
  return length;
}

/// Abort trigger for one invocation, combining the caller's trigger with a
/// cancellable timeout.
final class _InvocationAbort {
  _InvocationAbort({required Future<void>? abortTrigger, required this.timeout}) {
    if (abortTrigger != null) {
      // A caller may reuse a long-lived trigger. Do not retain completed requests.
      final weak = WeakReference<_InvocationAbort>(this);
      unawaited(abortTrigger.then<void>((_) => weak.target?._cancel(), onError: (Object _) {}));
    }
    final timeout = this.timeout;
    if (timeout == null) {
      trigger = abortTrigger;
      return;
    }
    final timedOut = Completer<void>();

    _timer = Timer(timeout, () {
      _timer = null;
      if (_disposed || canceled) return;
      didTimeOut = true;
      timedOut.complete();
      _abortBody?.call();
    });
    trigger = abortTrigger == null
        ? timedOut.future
        : Future.any(<Future<void>>[abortTrigger, timedOut.future]);
  }

  final Duration? timeout;

  /// Trigger handed to the transport, or `null` when nothing can abort.
  late final Future<void>? trigger;

  Timer? _timer;
  var _disposed = false;

  /// Whether the timeout elapsed before the invocation completed.
  var didTimeOut = false;

  bool canceled = false;
  void Function()? _abortBody;

  void _cancel() {
    if (_disposed || didTimeOut) return;
    canceled = true;
    _abortBody?.call();
  }

  void check() {
    if (didTimeOut) throw TimeoutException('HTTP request timed out.', timeout);
    if (canceled) throw const DartHttpCanceledException();
  }

  Never fail(Object error, StackTrace stack) {
    if (didTimeOut || canceled) check();
    Error.throwWithStackTrace(_transportFailure(error), stack);
  }

  Object _transportFailure(Object error) => switch (error) {
    TimeoutException() ||
    DartHttpCanceledException() ||
    DartHttpTransportException() ||
    Error() => error,
    _ => DartHttpTransportException(error),
  };

  /// Stops the timeout once the response is complete.
  void dispose() {
    if (_disposed) return;
    _disposed = true;
    _abortBody = null;
    _timer?.cancel();
    _timer = null;
  }

  /// Keeps the timeout armed while [body] streams and disposes it once the
  /// body completes or is cancelled.
  ///
  /// When the timeout fires mid-stream the body ends with a
  /// [TimeoutException] instead of looking like a complete body, regardless of
  /// how the transport reacts to the abort.
  Stream<List<int>> guardBody(Stream<List<int>> body) {
    if (trigger == null) {
      return body.handleError((Object error, StackTrace stack) => fail(error, stack));
    }
    late final StreamController<List<int>> controller;
    StreamSubscription<List<int>>? subscription;

    void abortBody() {
      if (_disposed || controller.isClosed) return;
      dispose();
      final pending = subscription;
      subscription = null;
      controller.addError(
        canceled
            ? const DartHttpCanceledException()
            : TimeoutException('The HTTP response body did not complete in time.', timeout),
      );
      unawaited(controller.close());
      if (pending != null) {
        unawaited(pending.cancel().catchError((Object _) {}));
      }
    }

    controller = StreamController<List<int>>(
      sync: true,
      onListen: () {
        if (didTimeOut || canceled) {
          unawaited(body.listen(null).cancel().catchError((Object _) {}));
          abortBody();
          return;
        }
        _abortBody = abortBody;
        subscription = body.listen(
          controller.add,
          onError: (Object error, StackTrace stackTrace) {
            if (didTimeOut || canceled) {
              abortBody();
              return;
            }
            controller.addError(_transportFailure(error), stackTrace);
          },
          onDone: () {
            if (didTimeOut || canceled) {
              abortBody();
              return;
            }
            dispose();
            subscription = null;
            unawaited(controller.close());
          },
        );
      },
      onPause: () => subscription?.pause(),
      onResume: () => subscription?.resume(),
      onCancel: () {
        dispose();
        final pending = subscription;
        subscription = null;
        return pending?.cancel();
      },
    );
    return controller.stream;
  }
}

String _escapeMultipartHeaderValue(String value) {
  return value.replaceAll(r'\', r'\\').replaceAll('"', r'\"');
}

/// Fully described generated-client invocation.
final class DartHttpClientInvocation<TResponse, TParams, TQuery, THeaders, TBody> {
  const DartHttpClientInvocation({
    required this.method,
    required this.pathTemplate,
    required this.success,
    this.errors = const <DartHttpClientErrorSpec>[],
    this.params,
    this.query,
    this.headers,
    this.body,
    this.abortTrigger,
    this.timeout,
    this.onMultipartUploadProgress,
  });

  /// HTTP method to send.
  final HttpMethod method;

  /// Route path template using Dart HTTP parameter syntax.
  final String pathTemplate;

  /// Expected success response metadata.
  final DartHttpClientResponseSpec<TResponse> success;

  /// Documented error response metadata.
  final List<DartHttpClientErrorSpec> errors;

  /// Optional path-parameter payload.
  final DartHttpClientRequestValue<TParams>? params;

  /// Optional query payload.
  final DartHttpClientRequestValue<TQuery>? query;

  /// Optional header payload.
  final DartHttpClientRequestValue<THeaders>? headers;

  /// Optional request body payload.
  final DartHttpClientRequestBody<TBody>? body;

  /// Optional trigger that aborts the underlying HTTP request when completed.
  final Future<void>? abortTrigger;

  /// Optional timeout that aborts the underlying HTTP request when elapsed.
  final Duration? timeout;

  /// Optional progress callback for generated multipart form-data uploads.
  final void Function(DartHttpMultipartUploadProgress progress)? onMultipartUploadProgress;
}

/// Fully described generated-client WebSocket invocation.
final class DartHttpClientWebSocketInvocation<TParams, TQuery, THeaders> {
  const DartHttpClientWebSocketInvocation({
    required this.pathTemplate,
    this.params,
    this.query,
    this.headers,
    this.protocols = const <String>[],
  });

  /// Route path template using Dart HTTP parameter syntax.
  final String pathTemplate;

  /// Optional path-parameter payload.
  final DartHttpClientRequestValue<TParams>? params;

  /// Optional query payload.
  final DartHttpClientRequestValue<TQuery>? query;

  /// Optional header payload.
  final DartHttpClientRequestValue<THeaders>? headers;

  /// Optional WebSocket subprotocols.
  final List<String> protocols;
}

/// Fully described generated-client WebTransport invocation.
final class DartHttpClientWebTransportInvocation<TParams, TQuery, THeaders> {
  const DartHttpClientWebTransportInvocation({
    required this.pathTemplate,
    this.params,
    this.query,
    this.headers,
  });

  /// Route path template using Dart HTTP parameter syntax.
  final String pathTemplate;

  /// Optional path-parameter payload.
  final DartHttpClientRequestValue<TParams>? params;

  /// Optional query payload.
  final DartHttpClientRequestValue<TQuery>? query;

  /// Optional header payload.
  final DartHttpClientRequestValue<THeaders>? headers;
}

/// Schema-backed generated-client request value.
final class DartHttpClientRequestValue<T> {
  const DartHttpClientRequestValue({this.schemaId, required this.value, this.encoder});

  /// Schema id used to encode [value], when one exists.
  final String? schemaId;

  /// Request value supplied by the generated client method.
  final T value;

  /// Encodes [value] into a transport value.
  final Object? Function(T value)? encoder;

  Object? encode() {
    final encoder = this.encoder;
    if (encoder == null) {
      return value;
    }
    return encoder(value);
  }
}

/// Schema-backed generated-client request body.
final class DartHttpClientRequestBody<T> {
  const DartHttpClientRequestBody({
    required this.contentType,
    this.schemaId,
    required this.value,
    this.encoder,
    this.encodeJsonBytes,
    this.bodyEncoder,
  }) : assert(bodyEncoder == null || (encoder == null && encodeJsonBytes == null));

  /// Request body content type.
  final String contentType;

  /// Schema id used to encode [value], when one exists.
  final String? schemaId;

  /// Request body value supplied by the generated client method.
  final T value;
  final HttpBodyEncoder<T>? bodyEncoder;

  /// Compatibility hook for previously generated JSON writers.
  final List<int> Function(T)? encodeJsonBytes;

  /// Encodes [value] into a transport body.
  final Object? Function(T value)? encoder;

  Object? encode() {
    final encoder = this.encoder;
    if (encoder == null) {
      return value;
    }
    return encoder(value);
  }
}

/// Expected generated-client response metadata.
final class DartHttpClientResponseSpec<T> {
  const DartHttpClientResponseSpec({
    required this.status,
    required this.contentType,
    this.responseMode = DartHttpClientResponseMode.stream,
    this.schemaId,
    this.decoder,
    this.bodyDecoder,
    this.verifyContentType = false,
  }) : assert(bodyDecoder == null || decoder == null);

  final HttpBodyDecoder<T>? bodyDecoder;

  /// Check the media type before parsing a buffered success.
  final bool verifyContentType;

  void validateContentType(String actual) {
    if (verifyContentType && !HttpMediaType(contentType).matches(HttpMediaType(actual))) {
      throw const FormatException('Unexpected success content type');
    }
  }

  /// Expected HTTP status code.
  final int status;

  /// Expected response content type.
  final String contentType;

  /// Expected response delivery semantics.
  final DartHttpClientResponseMode responseMode;

  /// Schema id used to decode the response body, when one exists.
  final String? schemaId;

  /// Decodes the response body into [T].
  final T Function(Object? value)? decoder;
}

/// Typed response object returned by generated HTTP clients.
typedef DartHttpClientResponseObject<T> = DartHttpResponse<T, DartHttpClientError>;

typedef DartHttpUnexpectedErrorFactory<E extends DartHttpClientError> = E Function(
  DartHttpClientResponse response,
  Object? body,
  bool malformed,
  bool truncated,
);

/// Buffered response with the endpoint's decoded failure type.
final class DartHttpResponse<T, E extends DartHttpClientError> {
  const DartHttpResponse({
    required this.status,
    required this.contentType,
    this.headers = const <String, String>{},
    this._rawBody,
    this._rawBodyBytes,
    this.data,
    this.error,
    this.unexpectedReason,
  });

  /// Actual HTTP response status.
  final int status;

  /// Actual HTTP response content type.
  final String contentType;

  /// Actual HTTP response headers.
  final Map<String, String> headers;

  final String? _rawBody;
  final Uint8List? _rawBodyBytes;

  /// Raw transport response body decoded as UTF-8 text.
  ///
  /// Decoded lazily on first access and cached, so binary responses never pay
  /// for (or fail on) text decoding.
  String get rawBody => _lazyRawBody(this, _rawBody, _rawBodyBytes);

  /// Raw transport response body bytes.
  Uint8List get rawBodyBytes => _lazyRawBodyBytes(this, _rawBody, _rawBodyBytes);

  /// Decoded success payload when [isSuccess] is true.
  final T? data;

  /// Decoded endpoint error when [isSuccess] is false.
  final E? error;

  /// Populated by the client when no declared variant could be decoded.
  final DartHttpUnexpectedReason? unexpectedReason;

  /// Whether this response matched the generated success status.
  bool get isSuccess => error == null;

  /// Check a mutation that does not need its success payload.
  void throwIfError() {
    if (error case final failure?) throw failure;
  }

  /// Returns [data] or throws when the response is an error or has no data.
  T get requireData {
    throwIfError();
    if (data case final data?) {
      return data;
    }
    throw StateError('Expected Dart HTTP client response data.');
  }
}

/// Typed response object returned by generated streaming HTTP clients.
typedef DartHttpClientStreamedResponseObject = DartHttpStreamedResponse<DartHttpClientError>;

/// Streamed response with the endpoint's decoded failure type.
final class DartHttpStreamedResponse<E extends DartHttpClientError> {
  const DartHttpStreamedResponse({
    required this.status,
    required this.contentType,
    this.headers = const <String, String>{},
    required this.bodyStream,
    this.error,
    this.unexpectedReason,
  });

  /// Actual HTTP response status.
  final int status;

  /// Actual HTTP response content type.
  final String contentType;

  /// Actual HTTP response headers.
  final Map<String, String> headers;

  /// Raw transport response stream when [isSuccess] is true.
  final Stream<List<int>> bodyStream;

  /// Decoded endpoint error when [isSuccess] is false.
  final E? error;

  /// Populated by the client when no declared variant could be decoded.
  final DartHttpUnexpectedReason? unexpectedReason;

  /// Whether this response matched the generated success status.
  bool get isSuccess => error == null;

  /// Check a mutation that does not need its success payload.
  void throwIfError() {
    if (error case final failure?) throw failure;
  }

  /// Response body length from the `Content-Length` header, when available.
  int? get contentLength {
    for (final entry in headers.entries) {
      if (entry.key.toLowerCase() != 'content-length') {
        continue;
      }
      final value = int.tryParse(entry.value.trim());
      return value != null && value >= 0 ? value : null;
    }
    return null;
  }

  /// Returns [bodyStream] or throws when the response is an error.
  Stream<List<int>> get requireBodyStream {
    throwIfError();
    return bodyStream;
  }

  /// Returns the response body stream and reports progress as it is consumed.
  ///
  /// [totalBytes] overrides the response `Content-Length` when the caller has
  /// more accurate metadata. Progress is reported after each emitted chunk.
  Stream<List<int>> bodyStreamWithProgress({
    required void Function(DartHttpClientDownloadProgress progress) onProgress,
    int? totalBytes,
  }) async* {
    final resolvedTotalBytes = totalBytes ?? contentLength;
    var bytesReceived = 0;
    await for (final chunk in requireBodyStream) {
      bytesReceived += chunk.length;
      onProgress(
        DartHttpClientDownloadProgress(
          bytesReceived: bytesReceived,
          totalBytes: resolvedTotalBytes,
        ),
      );
      yield chunk;
    }
  }
}

/// Download progress for a streamed generated-client response body.
final class DartHttpClientDownloadProgress {
  const DartHttpClientDownloadProgress({required this.bytesReceived, required this.totalBytes});

  /// Response body bytes received from the client transport.
  final int bytesReceived;

  /// Total response body bytes, when known before downloading.
  final int? totalBytes;

  /// Completed download fraction, or `null` when [totalBytes] is unknown.
  double? get fraction {
    final totalBytes = this.totalBytes;
    if (totalBytes == null || totalBytes == 0) {
      return null;
    }
    return bytesReceived / totalBytes;
  }
}

/// Base for generated endpoint-specific failures outside the declared contract.
abstract base class DartHttpUnexpectedError extends DartHttpClientError {
  DartHttpUnexpectedError(super.response, super.body, super.malformed, super.truncated)
    : super.unexpected();
}

/// Generic non-success response metadata returned by generated HTTP clients.
class DartHttpClientError implements Exception {
  DartHttpClientError.unexpected(
    DartHttpClientResponse response,
    Object? body,
    bool malformed,
    bool truncated,
  ) : this(
        status: response.status,
        kind: DartHttpClientErrorKind.unknownStatus,
        contentType: response.contentType,
        headers: response.headers,
        rawBodyBytes: response.bodyBytes,
        body: body,
        malformed: malformed,
        truncated: truncated,
      );

  DartHttpClientError.documented(
    DartHttpClientResponse response,
    Object? body,
    DartHttpClientErrorSpec spec,
  ) : this(
        status: response.status,
        code: spec.code,
        kind: DartHttpClientErrorKind.documented,
        contentType: response.contentType,
        headers: response.headers,
        rawBodyBytes: response.bodyBytes,
        body: body,
      );

  /// JSON or the declared payload failed to decode.
  final bool malformed;

  /// A failed stream exceeded the retained byte limit.
  final bool truncated;

  /// Original JSON discriminator, including unfamiliar server codes.
  String? get wireCode => switch (body) {
    {'code': final String value} => value,
    _ => null,
  };

  @override
  String toString() => 'HTTP $status${code == null ? "" : " $code"}';

  const DartHttpClientError({
    this.malformed = false,
    this.truncated = false,
    required this.status,
    this.code,
    required this.kind,
    required this.contentType,
    this.headers = const <String, String>{},
    this._rawBody,
    this._rawBodyBytes,
    this.body,
  });

  /// Actual HTTP response status.
  final int status;

  /// Matched code, or null when the response cannot be identified safely.
  final String? code;

  /// Whether this error matched route metadata.
  final DartHttpClientErrorKind kind;

  /// Actual HTTP response content type.
  final String contentType;

  /// Actual HTTP response headers.
  final Map<String, String> headers;

  final String? _rawBody;
  final Uint8List? _rawBodyBytes;

  /// Raw transport response body decoded as UTF-8 text.
  ///
  /// Decoded lazily on first access and cached, so binary responses never pay
  /// for (or fail on) text decoding.
  String get rawBody => _lazyRawBody(this, _rawBody, _rawBodyBytes);

  /// Raw transport response body bytes.
  Uint8List get rawBodyBytes => _lazyRawBodyBytes(this, _rawBody, _rawBodyBytes);

  /// Generic decoded error body.
  final Object? body;
}

final Expando<String> _rawBodyTextCache = Expando<String>('DartHttpClient rawBody');
final Expando<Uint8List> _rawBodyBytesCache = Expando<Uint8List>('DartHttpClient rawBodyBytes');

String _lazyRawBody(Object owner, String? text, Uint8List? bytes) {
  if (text != null) return text;
  if (bytes == null || bytes.isEmpty) return '';
  return _rawBodyTextCache[owner] ??= utf8.decode(bytes, allowMalformed: true);
}

Uint8List _lazyRawBodyBytes(Object owner, String? text, Uint8List? bytes) {
  if (bytes != null) return bytes;
  return _rawBodyBytesCache[owner] ??= utf8.encode(text ?? '');
}

const _jsonEncoder = JsonBodyEncoder<Object?>();
const _jsonDecoder = JsonBodyDecoder<Object?>();

Future<(Uint8List, bool)> _collectStreamBytes(Stream<List<int>> stream, int limit) async {
  final builder = BytesBuilder(copy: false);
  await for (final chunk in stream) {
    final remaining = limit - builder.length;
    if (chunk.length > remaining) {
      if (remaining > 0) builder.add(chunk.sublist(0, remaining));
      return (builder.takeBytes(), true);
    }
    if (chunk.isNotEmpty) builder.add(chunk);
  }
  return (builder.takeBytes(), false);
}

/// Why the client returned the endpoint's unexpected variant.
enum DartHttpUnexpectedReason {
  unknownStatus,

  /// Includes a missing code when the endpoint requires one.
  unknownCode,
  malformed,
  truncated,
}

/// Error classification for generated HTTP client responses.
enum DartHttpClientErrorKind { documented, unknownStatus }

/// Documented error response metadata used by generated client invocations.
final class DartHttpClientErrorSpec {
  const DartHttpClientErrorSpec({required this.status, this.code, this.decoder});

  final DartHttpClientError Function(DartHttpClientResponse, Object?, DartHttpClientErrorSpec)?
  decoder;

  /// Documented HTTP error status.
  final int status;

  /// Optional stable application error code.
  final String? code;
}

/// Writes a closed single-string object. Generated prefixes include the opening
/// quote of the value. Delegate escaping and Unicode to the SDK JSON codec.
List<int> encodeJsonStringField(List<int> prefix, String key, String value) {
  for (var i = 0; i < value.length; i++) {
    final unit = value.codeUnitAt(i);
    if (unit < 32 || unit > 127 || unit == 34 || unit == 92) {
      return _jsonEncoder.encode(<String, String>{key: value});
    }
  }
  final output = Uint8List(prefix.length + value.length + 2);
  output.setAll(0, prefix);
  for (var i = 0; i < value.length; i++) {
    output[prefix.length + i] = value.codeUnitAt(i);
  }
  output[output.length - 2] = 34;
  output.last = 125;
  return output;
}
