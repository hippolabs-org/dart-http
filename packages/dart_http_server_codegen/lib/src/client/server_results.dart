part of 'dart_http_client_generator.dart';

/// Server results are separate from transport and client error classes. Only the
/// final route boundary should unwrap these, after a handler has returned.
extension DartHttpServerResultGenerator on DartHttpClientGenerator {
  String generateServerResults(
    DartHttpClientLibrarySpec spec, {
    DartHttpClientFormatterOptions formatterOptions = const DartHttpClientFormatterOptions(),
  }) {
    final results = _serverResults(spec);
    final models = _modelSpecs(spec, serverOnly: true);
    return _format(
      Library((b) {
        b.comments.add('GENERATED CODE - DO NOT MODIFY BY HAND.');
        if (results.isEmpty) return;
        b.directives.add(Directive.import('package:dart_http_core/dart_http_core.dart'));
        if (models.isNotEmpty) {
          b.directives.add(Directive.import('package:json_schema/json_schema.dart'));
        }
        if (spec.operations.any((op) => _hasResult(op) && _isBinaryOperation(op))) {
          b.directives.add(Directive.import('dart:typed_data'));
        }
        for (final import in spec.additionalImports) {
          b.directives.add(Directive.import(import));
        }
        b.body.addAll([...models, ...results]);
      }),
      formatterOptions: formatterOptions,
    );
  }

  List<Spec> _serverResults(DartHttpClientLibrarySpec spec) {
    final operations = spec.operations.where(_hasResult);
    if (!spec.exhaustiveErrors || operations.isEmpty) return [];
    final modelNames = {
      for (final schema in spec.schemas) ?_schemaTypeFromId(schema.id, spec.schemaTypes),
      for (final operation in spec.operations) operation.successType,
    };
    return [
      const Code('''
        sealed class DartHttpServerResult {
          const DartHttpServerResult._(this._body, [this._errorStatus]);
          final Object? _body;
          final int? _errorStatus;

          bool get isError => _errorStatus != null;

          Object? toResponse({List<HttpHeader> errorHeaders = const []}) {
            final status = _errorStatus;
            if (status == null) return _body;
            return RawResponse.json(status: status, body: _body, headers: errorHeaders);
          }
        }
      '''),
      for (final operation in operations) _resultClass(operation, spec, modelNames),
    ];
  }

  Code _resultClass(
    DartHttpClientOperation operation,
    DartHttpClientLibrarySpec spec,
    Set<String> modelNames,
  ) {
    final method = operation.resolvedMethodName;
    final prefix = '${method[0].toUpperCase()}${method.substring(1)}';
    final name = modelNames.contains('${prefix}Result')
        ? '${prefix}RouteResult'
        : '${prefix}Result';
    final out = StringBuffer('final class $name extends DartHttpServerResult {')
      ..writeln('const $name.success(${operation.successType} super.value) : super._();');
    final names = <String>{'success', 'isError', 'toResponse'};
    final seen = <(int, String?)>{};
    for (final error in operation.options.responses.errors) {
      final code = error.code;
      if (!seen.add((error.status, code))) continue;
      final stem = _ClientBindings._variant(error);
      var constructor = schemaModelFieldName(
        _lowerCamel(stem.substring(0, stem.length - 'HttpError'.length)),
      );
      if (!names.add(constructor)) {
        constructor = '${constructor}Status${error.status}';
        if (!names.add(constructor)) throw StateError('Duplicate $name.$constructor');
      }
      final schema = error.schema;
      if (schema != null && schema is! JsonObjectSchema) {
        throw StateError('Expected object error schema on $method');
      }
      final fields = schema is JsonObjectSchema
          ? _modelFieldSpecs(schema, {
              ...spec.schemaTypes,
              ...operation.schemaTypes,
            }, _ClientModelSource.json).where((field) => field.wireName != 'code').toList()
          : const <_ClientModelFieldSpec>[];
      final args = <String>[];
      final entries = <String>[if (code != null) "'code': ${_dartLiteral(code)}"];
      for (final field in fields) {
        final parameter = schemaModelFieldName(field.name);
        args.add('${field.required ? "required " : ""}${field.type} $parameter');
        final encoded = _encodeSchemaValue(
          field.schema,
          parameter,
          nullable: field.type.endsWith('?'),
          schemaTypes: field.schemaTypes,
        );
        final guard = field.required ? '' : 'if ($parameter != null) ';
        entries.add('$guard${_dartLiteral(field.wireName)}: $encoded');
      }
      final parameters = args.isEmpty ? '' : '{${args.join(", ")}}';
      final constant = args.isEmpty ? 'const ' : '';
      out.writeln(
        '$constant$name.$constructor($parameters) : super._('
        '$constant<String, Object?>{${entries.join(", ")}}, ${error.status});',
      );
    }
    return Code('${out.toString()}}');
  }
}

bool _hasResult(DartHttpClientOperation operation) =>
    operation.options.responses.errors.isNotEmpty && !_isSseOperation(operation);

String _dartLiteral(String value) => literalString(value).accept(DartEmitter()).toString();
