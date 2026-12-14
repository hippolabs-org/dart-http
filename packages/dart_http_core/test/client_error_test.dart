import 'dart:convert';

import 'package:dart_http_core/dart_http_core.dart';
import 'package:test/test.dart';

final class _Missing extends DartHttpClientError {
  _Missing(super.response, super.body, super.spec) : super.documented();
}

const _first = DartHttpClientErrorSpec(status: 404, code: 'first');
const _second = DartHttpClientErrorSpec(status: 404, code: 'second', decoder: _Missing.new);

final class _Client extends DartHttpClientBase {
  _Client(_Transport transport)
    : super(baseUri: Uri.parse('https://example.test'), transport: transport);
  @override
  int get maxStreamErrorBytes => 32;
}

final class _Transport implements HttpClientTransport {
  String text = '{"code":"second"}';
  String mime = 'application/problem+json; charset=UTF-8';
  bool closed = false;
  @override
  Future<DartHttpClientResponse> send(DartHttpClientRequest request) async =>
      DartHttpClientResponse(status: 404, contentType: mime, bodyBytes: utf8.encode(text));
  @override
  Future<DartHttpClientStreamedResponse> sendStream(DartHttpClientRequest request) async =>
      DartHttpClientStreamedResponse(status: 404, contentType: mime, bodyStream: _stream());
  Stream<List<int>> _stream() async* {
    try {
      yield utf8.encode(text);
      if (text.length > 32) fail('continued after the limit');
    } finally {
      closed = true;
    }
  }
}

DartHttpClientInvocation<Object?, Never, Never, Never, Never> _request([
  List<DartHttpClientErrorSpec> errors = const [_first, _second],
]) => DartHttpClientInvocation<Object?, Never, Never, Never, Never>(
  method: HttpMethod.get,
  pathTemplate: '/lookup',
  success: const DartHttpClientResponseSpec<Object?>(status: 200, contentType: 'application/json'),
  errors: errors,
);

void main() {
  test('failure categories and compatibility decoding preserve safe diagnostics', () {
    const error = DartHttpClientError(
      status: 403,
      kind: .unknownStatus,
      contentType: 'text/plain',
      body: '{"error":{"code":"private"}}',
    );
    expect(DartHttpFailureKind.from(error), DartHttpFailureKind.forbidden);
    expect(
      DartHttpFailureKind.from(const DartHttpCanceledException()),
      DartHttpFailureKind.canceled,
    );
    expect(DartHttpFailureKind.fromStatus(504), DartHttpFailureKind.timeout);
    expect(error.compatibilityCode, 'private');
    expect(error.code, isNull);
    expect(error.toString(), isNot(contains('private')));
    expect(legacyHttpErrorCode('{'), isNull);
    expect(legacyHttpErrorCode('{"code":4}'), isNull);
  });

  test('distinguishes an undeclared status from an unknown code on both transports', () async {
    final client = _Client(_Transport());
    for (final (specs, reason) in [
      (const <DartHttpClientErrorSpec>[], DartHttpUnexpectedReason.unknownStatus),
      (const [_first], DartHttpUnexpectedReason.unknownCode),
      (const [_second], null),
    ]) {
      expect((await client.invoke(_request(specs))).unexpectedReason, reason);
      expect((await client.invokeStream(_request(specs))).unexpectedReason, reason);
    }
  });

  test('static path fast path still rejects missing path parameters', () async {
    final client = _Client(_Transport());
    await expectLater(
      client.invoke(
        const DartHttpClientInvocation<Object?, Never, Never, Never, Never>(
          method: HttpMethod.get,
          pathTemplate: '/lookup/<id>',
          success: DartHttpClientResponseSpec<Object?>(
            status: 200,
            contentType: 'application/json',
          ),
        ),
      ),
      throwsStateError,
    );
  });
  test('direct string encoder matches JSON bytes for escaped and non-ASCII input', () {
    for (final value in ['', 'ascii', 'ä😀', 'a"b', '\n', r'a\b', String.fromCharCode(0xd800)]) {
      expect(
        encodeJsonStringField(const [123, 34, 105, 100, 34, 58, 34], 'id', value),
        utf8.encode(jsonEncode({'id': value})),
      );
    }
  });

  test('matches exact code in either order and preserves diagnostics on throw', () async {
    final client = _Client(_Transport());
    for (final specs in [
      [_first, _second],
      [_second, _first],
    ]) {
      final response = await client.invoke(_request(specs));
      expect(response.error, isA<_Missing>());
      expect(response.error!.wireCode, 'second');
      expect(() => response.requireData, throwsA(same(response.error)));
      final stream = await client.invokeStream(_request(specs));
      expect(stream.error, isA<_Missing>());
      expect(() => stream.requireBodyStream, throwsA(same(stream.error)));
    }
  });
  test('ambiguous, unknown and malformed errors never impersonate a declared code', () async {
    final transport = _Transport();
    final client = _Client(transport);
    for (final body in ['{}', '{"code":"future"}', '{"code":null}', '{"code":2}', '{']) {
      transport.text = body;
      final response = await client.invoke(_request());
      expect(response.error!.code, isNull);
      expect(response.error!.rawBody, body);
      expect(response.error!.malformed, body != '{}' && !body.contains('future'));
    }
    transport.text = '{"code":"future"}';
    expect((await client.invoke(_request([_first]))).error!.wireCode, 'future');
    transport.text = '{}';
    expect((await client.invoke(_request([_first]))).error!.code, isNull);
    transport.mime = 'application/jsonp';
    transport.text = '{"code":"second"}';
    expect((await client.invoke(_request())).error!.code, isNull);
  });
  test('only code-less declarations can match a missing discriminator', () async {
    final wire = _Transport();
    final client = _Client(wire);
    for (final mime in ['text/html', 'application/json']) {
      wire.mime = mime;
      wire.text = mime == 'text/html' ? '<html>proxy</html>' : '{}';
      final request = _request([_second]);
      expect((await client.invoke(request)).error!.kind, DartHttpClientErrorKind.unknownStatus);
      expect(
        (await client.invokeStream(request)).error!.kind,
        DartHttpClientErrorKind.unknownStatus,
      );
      final uncoded = _request(const [DartHttpClientErrorSpec(status: 404)]);
      expect((await client.invoke(uncoded)).error!.kind, DartHttpClientErrorKind.documented);
    }
  });

  test('schema validation failures preserve wire information', () async {
    final client = _Client(_Transport());
    for (final cause in [ArgumentError(), StateError('bad enum'), const FormatException()]) {
      final result = await client.invoke(
        _request([
          DartHttpClientErrorSpec(status: 404, code: 'second', decoder: (_, _, _) => throw cause),
        ]),
      );
      expect(result.error!.malformed, isTrue);
      expect(result.unexpectedReason, DartHttpUnexpectedReason.malformed);
      expect(result.error!.wireCode, 'second');
    }
  });
  test('oversized download errors are canceled without parsing partial data', () async {
    final transport = _Transport()..text = '{"code":"second"}${' ' * 100}';
    final response = await _Client(transport).invokeStream(_request());
    expect(transport.closed, isTrue);
    expect(response.error!.truncated, isTrue);
    expect(response.unexpectedReason, DartHttpUnexpectedReason.truncated);
    expect(response.error!.rawBodyBytes, hasLength(32));
    expect(response.error!.code, isNull);
  });
}
