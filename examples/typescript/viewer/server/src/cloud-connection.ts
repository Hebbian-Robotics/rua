const RUA_CLOUD_API_URL = "https://api.hebbianrobotics.com";

export function defaultApiUrlForToken(token: string): string {
  if (/^rua_cloud_account_[0-9A-Fa-f]{64}$/.test(token))
    return RUA_CLOUD_API_URL;
  throw new Error("Set --api-url or RUA_API_URL for this token.");
}
