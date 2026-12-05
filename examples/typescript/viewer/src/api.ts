import { ruaRequest } from "hebbian-rua";

export async function serverJson(
  path: string,
  init?: RequestInit,
): Promise<unknown> {
  return ruaRequest(path, { cache: "no-store", ...init });
}
