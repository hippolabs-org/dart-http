import 'package:dart_http_core/dart_http_core.dart';
import 'package:test/test.dart';

void main() {
  test('matches the complete media type and preserves the original parameters', () {
    const header = ' \tMuLtiPart/Form-Data \t; boundary="Aa;Bb"';
    const type = HttpMediaType(header);
    expect(type.essence, 'multipart/form-data');
    expect(type.value, header);
    expect(type.isMultipart, isTrue);
    expect(HttpMediaType.multipart.matches(type), isTrue);
    expect(type.matches(const HttpMediaType('MULTIPART/form-data; boundary=X')), isTrue);
    expect(type.matches(const HttpMediaType('multipart/*')), isFalse);
    for (final empty in ['', ' \t', '; charset=utf-8']) {
      expect(HttpMediaType(empty).matches(HttpMediaType(empty)), isFalse);
    }
  });

  test('distinguishes JSON compatibility from an exact content type', () {
    const problem = HttpMediaType('Application/Problem+JSON; charset=UTF-8');
    expect(problem.isJson, isTrue);
    expect(problem.matches(HttpMediaType.json), isFalse);
    expect(
      HttpMediaType.json.matches(const HttpMediaType('APPLICATION/JSON ; charset=utf-8')),
      isTrue,
    );
    for (final value in [
      'application/jsonp',
      'application/+json',
      '+json',
      'text/plain; name=a+json',
    ]) {
      expect(HttpMediaType(value).isJson, isFalse, reason: value);
    }
  });

  test('recognizes only the intended types and families', () {
    expect(const HttpMediaType('Text/Plain; charset=utf-8').isText, isTrue);
    expect(const HttpMediaType('text/plainx').isText, isFalse);
    expect(const HttpMediaType('TEXT/EVENT-STREAM; charset=utf-8').isEventStream, isTrue);
    expect(const HttpMediaType('Application/X-WWW-Form-Urlencoded').isForm, isTrue);
    expect(const HttpMediaType('application/x-www-form-urlencoded-extra').isForm, isFalse);
    for (final value in [
      'audio/wav',
      'IMAGE/png; name=foo',
      'Video/mp4',
      'application/octet-stream',
      'application/protobuf',
    ]) {
      expect(HttpMediaType(value).isBinary, isTrue, reason: value);
    }
    for (final value in [
      'audio/',
      'image',
      'video',
      'application/protobuf+json',
      'application/octet-streamx',
    ]) {
      expect(HttpMediaType(value).isBinary, isFalse, reason: value);
    }
  });
}
