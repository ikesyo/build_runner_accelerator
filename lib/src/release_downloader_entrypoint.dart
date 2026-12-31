import 'dart:io';
import 'dart:isolate';

import 'release_downloader.dart';
import 'release_downloader_codec.dart';

Future<void> main(List<String> arguments, [Object? message]) async {
  void sendResponse(ReleaseDownloaderResponse response) {
    if (message is SendPort) {
      message.send(response.toWire());
    } else {
      stdout.writeln(response.encodeJson());
      if (!response.ok) exitCode = 1;
    }
  }

  final request = ReleaseDownloaderRequest.tryFromArguments(arguments);
  if (request == null) {
    sendResponse(
      const ReleaseDownloaderResponse.failure(
        invalidReleaseDownloaderInvocationMessage,
      ),
    );
    return;
  }

  try {
    final downloader = ReleaseDownloader(
      cacheDirectory: request.cacheDirectory,
      baseUrl: request.baseUrl,
    );
    final path = await downloader.ensureInstalled(
      version: request.version,
      target: request.target,
      binaryName: request.binaryName,
    );
    sendResponse(ReleaseDownloaderResponse.success(path));
  } on Object catch (error, stackTrace) {
    sendResponse(
      ReleaseDownloaderResponse.failure(
        error.toString(),
        stack: stackTrace.toString(),
      ),
    );
  }
}
