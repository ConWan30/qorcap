"""Exit codes and the error type shared by all QorAtlas commands."""

EXIT_OK = 0
EXIT_BAD_INPUT = 2
EXIT_UNSUPPORTED_DEVICE = 3
EXIT_OUTPUT_EXISTS = 4
EXIT_MOMENT_IN_GAP = 5
EXIT_SEALED_SESSION = 6


class QorAtlasError(Exception):
    def __init__(self, message: str, code: int = EXIT_BAD_INPUT):
        super().__init__(message)
        self.code = code
