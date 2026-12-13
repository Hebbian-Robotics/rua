const RUA_CLOUD_API_URL = "https://api.hebbianrobotics.com";
const RUA_CLOUD_ISSUER = "https://mybtjxwounfbatvdperz.supabase.co/auth/v1";

export function defaultApiUrlForToken(token: string): string {
  if (/^rua_cloud_account_[0-9A-Fa-f]{64}$/.test(token))
    return RUA_CLOUD_API_URL;
  const segments = token.split(".");
  // CONSTRAINT: This claim only routes the credential. Rua Cloud verifies its signature.
  if (segments.length === 3 && segments[1]) {
    try {
      const claims: unknown = JSON.parse(
        Buffer.from(segments[1], "base64url").toString("utf8"),
      );
      if (object(claims)["iss"] === RUA_CLOUD_ISSUER) return RUA_CLOUD_API_URL;
    } catch {
      // WHY: Opaque or malformed tokens require an explicit destination.
    }
  }
  throw new Error(
    "Set --api-url or RUA_API_URL for this token. Only production Rua Cloud account tokens select Rua Cloud automatically.",
  );
}

function object(input: unknown): Record<string, unknown> {
  if (typeof input !== "object" || input === null || Array.isArray(input))
    throw new Error("Expected a controller object.");
  return input as Record<string, unknown>;
}
