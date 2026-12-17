function isMissingFileError(error: unknown): boolean {
  return error instanceof Error && "code" in error && error.code === "ENOENT";
}

export function loadOptionalDotEnvFilePreservingEnvironment(
  path?: string,
): void {
  try {
    if (path === undefined) process.loadEnvFile();
    else process.loadEnvFile(path);
  } catch (error) {
    if (!isMissingFileError(error)) throw error;
  }
}

export function loadOptionalDotEnvFilePreservingEnvironmentBestEffort(
  path?: string,
): void {
  try {
    loadOptionalDotEnvFilePreservingEnvironment(path);
  } catch {
    return;
  }
}
