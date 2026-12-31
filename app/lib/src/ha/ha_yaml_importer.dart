import 'dart:convert';

import 'package:flutter/foundation.dart';

import 'ha_odl_composer_models.dart';

/// Parsed Home Assistant `opendisplay.drawcustom` dashboard payload ready to
/// load into [HaDashboardController].
@immutable
class HaImportedDashboard {
  const HaImportedDashboard({
    required this.elements,
    this.deviceId,
    this.background,
    this.rotate,
    this.dither,
    this.refreshType,
  });

  final List<HaOdlElement> elements;
  final String? deviceId;
  final String? background;
  final int? rotate;
  final String? dither;
  final String? refreshType;
}

/// Mutually exclusive outcome of [HaDrawcustomYamlImporter.parse].
sealed class HaImportResult {
  const HaImportResult();
}

final class HaImportSuccess extends HaImportResult {
  const HaImportSuccess(this.dashboard);

  final HaImportedDashboard dashboard;
}

final class HaImportFailure extends HaImportResult {
  const HaImportFailure(this.errors);

  final List<String> errors;

  String get summary => errors.join('\n');
}

/// Dependency-free Home Assistant `opendisplay.drawcustom` YAML & ODL JSON
/// importer. Round-trips everything emitted by [HaDrawcustomYamlGenerator]
/// (`actionCall`, `fullAutomation`, bare `data`/`elements` maps, or bare
/// element lists) with clear, human-readable validation errors on malformed
/// input.
abstract final class HaDrawcustomYamlImporter {
  static final RegExp _statesExpr = RegExp(
    r'''\{\{\s*states\(\s*['"]([^'"]+)['"]\s*\)(?:\s*\|[^}]*)?\s*\}\}''',
  );
  static final RegExp _stateAttrExpr = RegExp(
    r'''\{\{\s*state_attr\(\s*['"]([^'"]+)['"]\s*,\s*['"]([^'"]+)['"]\s*\)(?:\s*\|[^}]*)?\s*\}\}''',
  );

  static const Set<String> _supportedTypes = {
    'text',
    'multiline',
    'icon',
    'progress_bar',
    'plot',
    'rectangle',
    'circle',
    'line',
    'qrcode',
  };

  /// Parses Home Assistant `opendisplay.drawcustom` YAML or ODL JSON into a
  /// validated [HaImportedDashboard].
  static HaImportResult parse(String rawInput) {
    final trimmed = rawInput.trim();
    if (trimmed.isEmpty) {
      return const HaImportFailure([
        'Input is empty. Paste Home Assistant opendisplay.drawcustom YAML or ODL JSON.',
      ]);
    }

    Object? decoded;
    if (trimmed.startsWith('{') || trimmed.startsWith('[')) {
      try {
        decoded = jsonDecode(trimmed);
      } on FormatException catch (err) {
        return HaImportFailure(['Invalid JSON: ${err.message}']);
      }
    } else {
      try {
        decoded = _MiniYamlParser(rawInput).parse();
      } on _YamlSyntaxError catch (err) {
        return HaImportFailure([err.message]);
      }
    }

    return _decodeRoot(decoded);
  }

  static HaImportResult _decodeRoot(Object? root) {
    if (root is List) {
      return _decodePayloadList(root);
    }
    if (root is! Map) {
      return const HaImportFailure([
        'Expected a Home Assistant YAML/JSON object or an array of ODL elements.',
      ]);
    }

    final map = _asStringMap(root);

    // 1. Full automation: actions: [ { action: opendisplay.drawcustom, ... } ]
    final actions = map['actions'] ?? map['action'];
    if (actions is List) {
      for (final item in actions) {
        if (item is Map) {
          final actionMap = _asStringMap(item);
          final actionName =
              (actionMap['action'] ?? actionMap['service'])?.toString() ?? '';
          if (actionName.contains('drawcustom') ||
              actionMap.containsKey('data')) {
            return _decodeActionMap(actionMap);
          }
        }
      }
      return const HaImportFailure([
        'Automation contains no opendisplay.drawcustom action with a data payload.',
      ]);
    }

    // 2. Action call: action/service + target + data
    if (map.containsKey('data') ||
        map.containsKey('action') ||
        map.containsKey('service')) {
      return _decodeActionMap(map);
    }

    // 3. Bare data / ODL scene map: { background: ..., payload/elements: [...] }
    if (map.containsKey('payload') || map.containsKey('elements')) {
      return _decodeDataMap(map);
    }

    return const HaImportFailure([
      'Could not find a "payload" or "elements" list. Paste a full opendisplay.drawcustom action, automation, or element list.',
    ]);
  }

  static HaImportResult _decodeActionMap(Map<String, Object?> actionMap) {
    final actionName = (actionMap['action'] ?? actionMap['service'])
        ?.toString();
    if (actionName != null &&
        actionName.isNotEmpty &&
        actionName != 'opendisplay.drawcustom') {
      return HaImportFailure([
        'Unsupported Home Assistant action "$actionName". Expected "opendisplay.drawcustom".',
      ]);
    }

    String? deviceId;
    final target = actionMap['target'];
    if (target is Map) {
      deviceId = _extractDeviceId(_asStringMap(target)['device_id']);
    }
    deviceId ??= _extractDeviceId(actionMap['device_id']);

    final data = actionMap['data'];
    if (data is! Map) {
      return const HaImportFailure([
        'Missing "data" mapping in opendisplay.drawcustom action.',
      ]);
    }
    return _decodeDataMap(_asStringMap(data), deviceId: deviceId);
  }

  static HaImportResult _decodeDataMap(
    Map<String, Object?> dataMap, {
    String? deviceId,
  }) {
    final rawPayload = dataMap['payload'] ?? dataMap['elements'];
    if (rawPayload is! List) {
      return const HaImportFailure([
        'Missing or invalid "payload" list (expected a YAML/JSON list of ODL elements).',
      ]);
    }

    final resolvedDeviceId = deviceId ?? _extractDeviceId(dataMap['device_id']);
    final background = _asStringOrNull(dataMap['background']);
    final rotate = _asIntOrNull(dataMap['rotate']);
    final dither = _asStringOrNull(dataMap['dither']);
    final refreshType = _asStringOrNull(dataMap['refresh_type']);

    return _decodePayloadList(
      rawPayload,
      deviceId: resolvedDeviceId,
      background: background,
      rotate: rotate,
      dither: dither,
      refreshType: refreshType,
    );
  }

  static HaImportResult _decodePayloadList(
    List<Object?> rawList, {
    String? deviceId,
    String? background,
    int? rotate,
    String? dither,
    String? refreshType,
  }) {
    if (rawList.isEmpty) {
      return const HaImportFailure([
        'The ODL payload list is empty. Add at least one element to import.',
      ]);
    }

    final elements = <HaOdlElement>[];
    final errors = <String>[];

    for (var i = 0; i < rawList.length; i++) {
      final item = rawList[i];
      if (item is! Map) {
        errors.add('Element #${i + 1}: expected a mapping/object.');
        continue;
      }
      final map = _asStringMap(item);
      final parsed = _parseElement(map, i, errors);
      if (parsed != null) {
        elements.add(parsed);
      }
    }

    if (errors.isNotEmpty) {
      return HaImportFailure(errors);
    }

    return HaImportSuccess(
      HaImportedDashboard(
        elements: elements,
        deviceId: deviceId,
        background: background,
        rotate: rotate,
        dither: dither,
        refreshType: refreshType,
      ),
    );
  }

  static HaOdlElement? _parseElement(
    Map<String, Object?> map,
    int index,
    List<String> errors,
  ) {
    final label = 'Element #${index + 1}';
    final rawType = _asStringOrNull(map['type'] ?? map['kind'])?.toLowerCase();
    if (rawType == null || rawType.isEmpty) {
      errors.add('$label: missing required "type" field.');
      return null;
    }
    if (!_supportedTypes.contains(rawType)) {
      errors.add(
        '$label: unsupported element type "$rawType". Supported: ${_supportedTypes.join(', ')}.',
      );
      return null;
    }

    final id = 'imp_${index + 1}';

    switch (rawType) {
      case 'text':
      case 'multiline':
        final x = _requireInt(map, 'x', label, rawType, errors);
        final y = _requireInt(map, 'y', label, rawType, errors);
        if (x == null || y == null) return null;
        final rawVal = _asStringOrNull(map['value'] ?? map['text']) ?? '';
        final binding = _extractTemplateBinding(rawVal);
        return HaOdlElement(
          id: id,
          type: rawType == 'multiline'
              ? HaOdlElementType.multiline
              : HaOdlElementType.text,
          x: x,
          y: y,
          text: binding == null ? rawVal : '',
          entityId: binding?.entityId,
          entityAttribute: binding?.attribute,
          prefix: binding?.prefix ?? '',
          suffix: binding?.suffix ?? '',
          font: _asStringOrNull(map['font']) ?? 'ppb.ttf',
          size: (_asIntOrNull(map['size']) ?? 24).clamp(8, 240),
          anchor: _asStringOrNull(map['anchor']) ?? 'lt',
          color: _asStringOrNull(map['color']) ?? 'black',
        );

      case 'icon':
        final x = _requireInt(map, 'x', label, rawType, errors);
        final y = _requireInt(map, 'y', label, rawType, errors);
        if (x == null || y == null) return null;
        final rawVal =
            _asStringOrNull(map['value'] ?? map['icon'] ?? map['icon_name']) ??
            'mdi:weather-sunny';
        final binding = _extractTemplateBinding(rawVal);
        return HaOdlElement(
          id: id,
          type: HaOdlElementType.icon,
          x: x,
          y: y,
          entityId: binding?.entityId,
          iconName: binding == null ? rawVal : 'mdi:weather-sunny',
          size: (_asIntOrNull(map['size']) ?? 32).clamp(8, 240),
          anchor: _asStringOrNull(map['anchor']) ?? 'lt',
          color: _asStringOrNull(map['color']) ?? 'black',
        );

      case 'progress_bar':
        final x = _requireInt(
          map,
          'x_start',
          label,
          rawType,
          errors,
          altKey: 'x',
        );
        final y = _requireInt(
          map,
          'y_start',
          label,
          rawType,
          errors,
          altKey: 'y',
        );
        final xEnd = _requireInt(map, 'x_end', label, rawType, errors);
        final yEnd = _requireInt(map, 'y_end', label, rawType, errors);
        if (x == null || y == null || xEnd == null || yEnd == null) return null;
        final rawProgress = map['progress'] ?? map['percent'];
        int percent = 76;
        String? entityId;
        if (rawProgress is num) {
          percent = rawProgress.round().clamp(0, 100);
        } else if (rawProgress != null) {
          final str = rawProgress.toString();
          final binding = _extractTemplateBinding(str);
          if (binding != null) {
            entityId = binding.entityId;
          } else {
            final parsedNum = double.tryParse(str);
            if (parsedNum != null) {
              percent = parsedNum.round().clamp(0, 100);
            }
          }
        }
        return HaOdlElement(
          id: id,
          type: HaOdlElementType.progressBar,
          x: x,
          y: y,
          xEnd: xEnd,
          yEnd: yEnd,
          entityId: entityId,
          percent: percent,
          fill: _asStringOrNull(map['fill']) ?? 'accent',
          outline: _asStringOrNull(map['outline']) ?? 'black',
          background: _asStringOrNull(map['background']) ?? 'white',
          showPercentage: _asBoolOrNull(map['show_percentage']) ?? true,
        );

      case 'plot':
        final x = _requireInt(
          map,
          'x_start',
          label,
          rawType,
          errors,
          altKey: 'x',
        );
        final y = _requireInt(
          map,
          'y_start',
          label,
          rawType,
          errors,
          altKey: 'y',
        );
        final xEnd = _requireInt(map, 'x_end', label, rawType, errors);
        final yEnd = _requireInt(map, 'y_end', label, rawType, errors);
        if (x == null || y == null || xEnd == null || yEnd == null) return null;
        String? entityId;
        String color = _asStringOrNull(map['color']) ?? 'black';
        int strokeWidth = _asIntOrNull(map['width']) ?? 2;
        bool smooth = true;
        final rawData = map['data'];
        if (rawData is List && rawData.isNotEmpty && rawData.first is Map) {
          final firstSeries = _asStringMap(rawData.first as Map);
          entityId = _asStringOrNull(firstSeries['entity']);
          color = _asStringOrNull(firstSeries['color']) ?? color;
          strokeWidth = _asIntOrNull(firstSeries['width']) ?? strokeWidth;
          smooth = _asBoolOrNull(firstSeries['smooth']) ?? true;
        }
        return HaOdlElement(
          id: id,
          type: HaOdlElementType.plot,
          x: x,
          y: y,
          xEnd: xEnd,
          yEnd: yEnd,
          entityId: entityId,
          color: color,
          strokeWidth: strokeWidth.clamp(1, 16),
          plotDurationSec: (_asIntOrNull(map['duration']) ?? 86400).clamp(
            60,
            604800,
          ),
          plotRoundValues: _asBoolOrNull(map['round_values']) ?? true,
          plotSmooth: smooth,
        );

      case 'rectangle':
        final x = _requireInt(
          map,
          'x_start',
          label,
          rawType,
          errors,
          altKey: 'x',
        );
        final y = _requireInt(
          map,
          'y_start',
          label,
          rawType,
          errors,
          altKey: 'y',
        );
        final xEnd = _requireInt(map, 'x_end', label, rawType, errors);
        final yEnd = _requireInt(map, 'y_end', label, rawType, errors);
        if (x == null || y == null || xEnd == null || yEnd == null) return null;
        return HaOdlElement(
          id: id,
          type: HaOdlElementType.rectangle,
          x: x,
          y: y,
          xEnd: xEnd,
          yEnd: yEnd,
          fill: _asStringOrNull(map['fill']) ?? 'white',
          outline: _asStringOrNull(map['outline']) ?? 'black',
          strokeWidth: (_asIntOrNull(map['width']) ?? 1).clamp(0, 24),
          radius: (_asIntOrNull(map['radius']) ?? 0).clamp(0, 120),
        );

      case 'circle':
        final x = _requireInt(map, 'x', label, rawType, errors);
        final y = _requireInt(map, 'y', label, rawType, errors);
        if (x == null || y == null) return null;
        return HaOdlElement(
          id: id,
          type: HaOdlElementType.circle,
          x: x,
          y: y,
          radius: (_asIntOrNull(map['radius']) ?? 16).clamp(4, 240),
          fill: _asStringOrNull(map['fill']) ?? 'accent',
          outline: _asStringOrNull(map['outline']) ?? 'black',
          strokeWidth: (_asIntOrNull(map['width']) ?? 2).clamp(0, 24),
        );

      case 'line':
        final x = _requireInt(
          map,
          'x_start',
          label,
          rawType,
          errors,
          altKey: 'x',
        );
        final y = _requireInt(
          map,
          'y_start',
          label,
          rawType,
          errors,
          altKey: 'y',
        );
        final xEnd = _requireInt(map, 'x_end', label, rawType, errors);
        final yEnd = _requireInt(map, 'y_end', label, rawType, errors);
        if (x == null || y == null || xEnd == null || yEnd == null) return null;
        return HaOdlElement(
          id: id,
          type: HaOdlElementType.line,
          x: x,
          y: y,
          xEnd: xEnd,
          yEnd: yEnd,
          color: _asStringOrNull(map['fill'] ?? map['color']) ?? 'black',
          strokeWidth: (_asIntOrNull(map['width']) ?? 2).clamp(1, 24),
        );

      case 'dlimg':
        final x = _requireInt(map, 'x', label, rawType, errors);
        final y = _requireInt(map, 'y', label, rawType, errors);
        if (x == null || y == null) return null;
        final xsize = (_asIntOrNull(map['xsize']) ?? 180).clamp(16, 2048);
        final ysize = (_asIntOrNull(map['ysize']) ?? 120).clamp(16, 2048);
        final rawUrl = _asStringOrNull(map['url']) ?? '';
        final binding = _extractTemplateBinding(rawUrl);
        return HaOdlElement(
          id: id,
          type: HaOdlElementType.dlimg,
          x: x,
          y: y,
          xEnd: x + xsize,
          yEnd: y + ysize,
          entityId: binding?.entityId,
          entityAttribute: binding?.attribute,
          imageUrl: binding == null ? rawUrl : '',
          resizeMethod: _asStringOrNull(map['resize_method']) ?? 'contain',
        );

      case 'qrcode':
        final x = _requireInt(map, 'x', label, rawType, errors);
        final y = _requireInt(map, 'y', label, rawType, errors);
        if (x == null || y == null) return null;
        final rawData =
            _asStringOrNull(map['data'] ?? map['value']) ??
            'https://opendisplay.org';
        final binding = _extractTemplateBinding(rawData);
        final explicitSize = _asIntOrNull(map['size']);
        final boxsize = _asIntOrNull(map['boxsize']);
        final size = (explicitSize ?? (boxsize != null ? boxsize * 20 : 64))
            .clamp(32, 160);
        return HaOdlElement(
          id: id,
          type: HaOdlElementType.qrcode,
          x: x,
          y: y,
          entityId: binding?.entityId,
          entityAttribute: binding?.attribute,
          prefix: binding?.prefix ?? '',
          suffix: binding?.suffix ?? '',
          qrData: binding == null ? rawData : 'https://opendisplay.org',
          size: size,
          color: _asStringOrNull(map['color']) ?? 'black',
          background:
              _asStringOrNull(map['bgcolor'] ?? map['background']) ?? 'white',
        );
    }
    return null;
  }

  static _TemplateBinding? _extractTemplateBinding(String raw) {
    final attrMatch = _stateAttrExpr.firstMatch(raw);
    if (attrMatch != null) {
      return _TemplateBinding(
        entityId: attrMatch.group(1)!,
        attribute: attrMatch.group(2)!,
        prefix: raw.substring(0, attrMatch.start),
        suffix: raw.substring(attrMatch.end),
      );
    }
    final stateMatch = _statesExpr.firstMatch(raw);
    if (stateMatch != null) {
      return _TemplateBinding(
        entityId: stateMatch.group(1)!,
        prefix: raw.substring(0, stateMatch.start),
        suffix: raw.substring(stateMatch.end),
      );
    }
    return null;
  }

  static int? _requireInt(
    Map<String, Object?> map,
    String key,
    String label,
    String typeName,
    List<String> errors, {
    String? altKey,
  }) {
    final raw = map.containsKey(key)
        ? map[key]
        : (altKey != null ? map[altKey] : null);
    final parsed = _asIntOrNull(raw);
    if (parsed == null) {
      errors.add('$label ("$typeName"): missing or invalid integer "$key".');
      return null;
    }
    return parsed;
  }

  static String? _extractDeviceId(Object? raw) {
    if (raw is String) {
      final trimmed = raw.trim();
      if (trimmed.isEmpty ||
          trimmed == 'REPLACE_WITH_YOUR_OPENDISPLAY_DEVICE_ID') {
        return null;
      }
      return trimmed;
    }
    if (raw is List && raw.isNotEmpty) {
      return _extractDeviceId(raw.first);
    }
    return null;
  }

  static Map<String, Object?> _asStringMap(Map<Object?, Object?> raw) {
    return {for (final entry in raw.entries) entry.key.toString(): entry.value};
  }

  static String? _asStringOrNull(Object? raw) {
    if (raw == null) return null;
    return raw.toString();
  }

  static int? _asIntOrNull(Object? raw) {
    if (raw is int) return raw;
    if (raw is double) return raw.round();
    if (raw is String) {
      final trimmed = raw.trim();
      return int.tryParse(trimmed) ?? double.tryParse(trimmed)?.round();
    }
    return null;
  }

  static bool? _asBoolOrNull(Object? raw) {
    if (raw is bool) return raw;
    if (raw is String) {
      final lower = raw.trim().toLowerCase();
      if (lower == 'true' || lower == 'yes' || lower == 'on') return true;
      if (lower == 'false' || lower == 'no' || lower == 'off') return false;
    }
    return null;
  }
}

class _TemplateBinding {
  const _TemplateBinding({
    required this.entityId,
    this.attribute,
    this.prefix = '',
    this.suffix = '',
  });

  final String entityId;
  final String? attribute;
  final String prefix;
  final String suffix;
}

class _YamlSyntaxError implements Exception {
  const _YamlSyntaxError(this.message);
  final String message;
}

class _YamlLine {
  const _YamlLine({
    required this.lineNumber,
    required this.indent,
    required this.content,
  });

  final int lineNumber;
  final int indent;
  final String content;
}

/// Minimal, strict indentation-based YAML parser for Home Assistant
/// `opendisplay.drawcustom` documents (block mappings, block sequences,
/// single/double quoted strings, comments, scalars, and empty `{}`/`[]`).
class _MiniYamlParser {
  _MiniYamlParser(String source) : _lines = _tokenize(source);

  final List<_YamlLine> _lines;
  int _pos = 0;

  static List<_YamlLine> _tokenize(String source) {
    final rawLines = source.replaceAll('\r\n', '\n').split('\n');
    final result = <_YamlLine>[];
    for (var i = 0; i < rawLines.length; i++) {
      final raw = rawLines[i];
      final lineNo = i + 1;
      var indent = 0;
      while (indent < raw.length && raw[indent] == ' ') {
        indent++;
      }
      if (indent < raw.length && raw[indent] == '\t') {
        throw _YamlSyntaxError(
          'YAML line $lineNo: tabs are not allowed for indentation (use spaces).',
        );
      }
      final stripped = _stripComment(raw.substring(indent), lineNo).trimRight();
      if (stripped.isEmpty || stripped == '---' || stripped == '...') {
        continue;
      }
      result.add(
        _YamlLine(lineNumber: lineNo, indent: indent, content: stripped),
      );
    }
    return result;
  }

  static String _stripComment(String text, int lineNo) {
    var inSingle = false;
    var inDouble = false;
    for (var i = 0; i < text.length; i++) {
      final ch = text[i];
      if (inDouble) {
        if (ch == '\\' && i + 1 < text.length) {
          i++;
        } else if (ch == '"') {
          inDouble = false;
        }
      } else if (inSingle) {
        if (ch == "'") {
          if (i + 1 < text.length && text[i + 1] == "'") {
            i++;
          } else {
            inSingle = false;
          }
        }
      } else {
        if (ch == '"') {
          inDouble = true;
        } else if (ch == "'") {
          inSingle = true;
        } else if (ch == '#' && (i == 0 || text[i - 1] == ' ')) {
          return text.substring(0, i);
        }
      }
    }
    if (inSingle || inDouble) {
      throw _YamlSyntaxError('YAML line $lineNo: unterminated quoted string.');
    }
    return text;
  }

  Object? parse() {
    if (_lines.isEmpty) {
      throw const _YamlSyntaxError('YAML document contains no data.');
    }
    final value = _parseNode(_lines.first.indent);
    if (_pos < _lines.length) {
      final extra = _lines[_pos];
      throw _YamlSyntaxError(
        'YAML line ${extra.lineNumber}: unexpected indentation or trailing content.',
      );
    }
    return value;
  }

  Object? _parseNode(int expectedIndent) {
    final line = _lines[_pos];
    if (_isSequenceItem(line.content)) {
      return _parseSequence(expectedIndent);
    }
    if (_findColonSeparator(line.content) != -1) {
      return _parseMapping(expectedIndent);
    }
    _pos++;
    return _parseScalar(line.content, line.lineNumber);
  }

  List<Object?> _parseSequence(int baseIndent) {
    final items = <Object?>[];
    while (_pos < _lines.length) {
      final line = _lines[_pos];
      if (line.indent < baseIndent) break;
      if (line.indent > baseIndent) {
        throw _YamlSyntaxError(
          'YAML line ${line.lineNumber}: unexpected indentation in list.',
        );
      }
      if (!_isSequenceItem(line.content)) break;

      final rest = line.content.length > 1
          ? line.content.substring(1).trimLeft()
          : '';
      _pos++;

      if (rest.isEmpty) {
        if (_pos < _lines.length && _lines[_pos].indent > baseIndent) {
          items.add(_parseNode(_lines[_pos].indent));
        } else {
          items.add(null);
        }
        continue;
      }

      final colon = _findColonSeparator(rest);
      if (colon != -1) {
        // Inline map head inside sequence item: `- type: text`
        final itemIndent = line.indent + 2;
        final map = <String, Object?>{};
        _parseMapEntryInto(map, rest, colon, line.lineNumber, itemIndent);
        while (_pos < _lines.length && _lines[_pos].indent >= itemIndent) {
          final next = _lines[_pos];
          if (next.indent > itemIndent) {
            throw _YamlSyntaxError(
              'YAML line ${next.lineNumber}: unexpected indentation inside list item.',
            );
          }
          final nextColon = _findColonSeparator(next.content);
          if (nextColon == -1) {
            throw _YamlSyntaxError(
              'YAML line ${next.lineNumber}: expected "key: value" inside list item.',
            );
          }
          _pos++;
          _parseMapEntryInto(
            map,
            next.content,
            nextColon,
            next.lineNumber,
            itemIndent,
          );
        }
        items.add(map);
      } else {
        items.add(_parseScalar(rest, line.lineNumber));
      }
    }
    return items;
  }

  Map<String, Object?> _parseMapping(int baseIndent) {
    final map = <String, Object?>{};
    while (_pos < _lines.length) {
      final line = _lines[_pos];
      if (line.indent < baseIndent) break;
      if (line.indent > baseIndent) {
        throw _YamlSyntaxError(
          'YAML line ${line.lineNumber}: unexpected indentation in mapping.',
        );
      }
      if (_isSequenceItem(line.content)) break;
      final colon = _findColonSeparator(line.content);
      if (colon == -1) {
        throw _YamlSyntaxError(
          'YAML line ${line.lineNumber}: expected "key: value".',
        );
      }
      _pos++;
      _parseMapEntryInto(map, line.content, colon, line.lineNumber, baseIndent);
    }
    return map;
  }

  void _parseMapEntryInto(
    Map<String, Object?> map,
    String text,
    int colonIndex,
    int lineNo,
    int keyIndent,
  ) {
    final rawKey = text.substring(0, colonIndex).trim();
    final key = _parseScalar(rawKey, lineNo)?.toString() ?? '';
    final valuePart = text.substring(colonIndex + 1).trim();

    if (valuePart.isEmpty) {
      if (_pos < _lines.length && _lines[_pos].indent > keyIndent) {
        map[key] = _parseNode(_lines[_pos].indent);
      } else if (_pos < _lines.length &&
          _lines[_pos].indent == keyIndent &&
          _isSequenceItem(_lines[_pos].content)) {
        // YAML allows sequences indented at the same level as their parent key.
        map[key] = _parseSequence(keyIndent);
      } else {
        map[key] = null;
      }
    } else {
      map[key] = _parseScalar(valuePart, lineNo);
    }
  }

  static bool _isSequenceItem(String content) =>
      content == '-' || content.startsWith('- ');

  static int _findColonSeparator(String text) {
    var inSingle = false;
    var inDouble = false;
    var braceDepth = 0;
    var bracketDepth = 0;
    for (var i = 0; i < text.length; i++) {
      final ch = text[i];
      if (inDouble) {
        if (ch == '\\' && i + 1 < text.length) {
          i++;
        } else if (ch == '"') {
          inDouble = false;
        }
      } else if (inSingle) {
        if (ch == "'") {
          if (i + 1 < text.length && text[i + 1] == "'") {
            i++;
          } else {
            inSingle = false;
          }
        }
      } else {
        if (ch == '"') {
          inDouble = true;
        } else if (ch == "'") {
          inSingle = true;
        } else if (ch == '{') {
          braceDepth++;
        } else if (ch == '}') {
          if (braceDepth > 0) braceDepth--;
        } else if (ch == '[') {
          bracketDepth++;
        } else if (ch == ']') {
          if (bracketDepth > 0) bracketDepth--;
        } else if (ch == ':' && braceDepth == 0 && bracketDepth == 0) {
          if (i + 1 == text.length || text[i + 1] == ' ') {
            return i;
          }
        }
      }
    }
    return -1;
  }

  static Object? _parseScalar(String raw, int lineNo) {
    final s = raw.trim();
    if (s.isEmpty) return '';
    if (s == '{}') return <String, Object?>{};
    if (s == '[]') return <Object?>[];

    if (s.startsWith('"')) {
      if (s.length < 2 || !s.endsWith('"')) {
        throw _YamlSyntaxError('YAML line $lineNo: unterminated double quote.');
      }
      return _unescapeDoubleQuoted(s.substring(1, s.length - 1));
    }

    if (s.startsWith("'")) {
      if (s.length < 2 || !s.endsWith("'")) {
        throw _YamlSyntaxError('YAML line $lineNo: unterminated single quote.');
      }
      return s.substring(1, s.length - 1).replaceAll("''", "'");
    }

    if ((s.startsWith('[') && s.endsWith(']')) ||
        (s.startsWith('{') && s.endsWith('}'))) {
      try {
        return jsonDecode(s);
      } catch (_) {
        // Fall through to simple flow list parsing if unquoted YAML items.
        if (s.startsWith('[') && s.endsWith(']')) {
          final inner = s.substring(1, s.length - 1).trim();
          if (inner.isEmpty) return <Object?>[];
          return [
            for (final part in inner.split(',')) _parseScalar(part, lineNo),
          ];
        }
      }
    }

    final lower = s.toLowerCase();
    if (lower == 'null' || lower == '~') return null;
    if (lower == 'true') return true;
    if (lower == 'false') return false;

    final intVal = int.tryParse(s);
    if (intVal != null) return intVal;
    final doubleVal = double.tryParse(s);
    if (doubleVal != null) return doubleVal;

    return s;
  }

  static String _unescapeDoubleQuoted(String inner) {
    final buf = StringBuffer();
    for (var i = 0; i < inner.length; i++) {
      final ch = inner[i];
      if (ch == '\\' && i + 1 < inner.length) {
        final next = inner[++i];
        switch (next) {
          case 'n':
            buf.write('\n');
          case 'r':
            buf.write('\r');
          case 't':
            buf.write('\t');
          case '"':
            buf.write('"');
          case '\\':
            buf.write('\\');
          default:
            buf.write(next);
        }
      } else {
        buf.write(ch);
      }
    }
    return buf.toString();
  }
}
