const RUA_CLOUD_API_URL = "https://api.hebbianrobotics.com";
const RUA_CLOUD_ISSUER = "https://mybtjxwounfbatvdperz.supabase.co/auth/v1";

export function defaultApiUrlForToken(token: string): string {
  if (/^rua_cloud_account_[0-9A-Fa-f]{64}$/.test(token))
    return RUA_CLOUD_API_URL;
  // CONSTRAINT: This claim only routes the credential. Hebbian RUA Cloud verifies its signature.
  const claims = decodeJwtClaimsIfWellFormed(token);
  if (claims?.["iss"] === RUA_CLOUD_ISSUER) return RUA_CLOUD_API_URL;
  throw new Error(
    "Set --api-url or RUA_API_URL for this token. Only production Hebbian RUA Cloud account tokens select Hebbian RUA Cloud automatically.",
  );
}

function decodeJwtClaimsIfWellFormed(
  token: string,
): Record<string, unknown> | null {
  const segments = token.split(".");
  if (segments.length !== 3 || !segments[1]) return null;
  try {
    const claims: unknown = JSON.parse(
      Buffer.from(segments[1], "base64url").toString("utf8"),
    );
    return typeof claims === "object" &&
      claims !== null &&
      !Array.isArray(claims)
      ? (claims as Record<string, unknown>)
      : null;
  } catch {
    return null;
  }
}
