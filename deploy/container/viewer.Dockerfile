# syntax=docker/dockerfile:1
FROM node:24-trixie-slim AS manifests

WORKDIR /app
RUN corepack enable
COPY package.json pnpm-lock.yaml pnpm-workspace.yaml ./
COPY typescript-client/package.json typescript-client/
COPY examples/typescript/agent/package.json examples/typescript/agent/
FROM manifests AS build
RUN --mount=type=cache,target=/root/.local/share/pnpm/store pnpm install --frozen-lockfile
COPY . .
RUN pnpm build

FROM manifests AS production-dependencies
RUN --mount=type=cache,target=/root/.local/share/pnpm/store pnpm install --prod --frozen-lockfile

FROM node:24-trixie-slim AS viewer
WORKDIR /app
ENV NODE_ENV=production AGENT_HOST=0.0.0.0 AGENT_PORT=8793
COPY --from=build --chown=node:node /app/package.json /app/
COPY --from=production-dependencies --chown=node:node /app/node_modules /app/node_modules
COPY --from=build --chown=node:node /app/dist/viewer /app/dist/viewer
COPY --from=production-dependencies --chown=node:node /app/examples/typescript/agent /app/examples/typescript/agent
COPY --from=build --chown=node:node /app/examples/typescript/agent/src /app/examples/typescript/agent/src
COPY --from=build --chown=node:node /app/examples/typescript/viewer /app/examples/typescript/viewer
COPY --from=production-dependencies --chown=node:node /app/typescript-client /app/typescript-client
COPY --from=build --chown=node:node /app/typescript-client/src /app/typescript-client/src
USER node
EXPOSE 8793
CMD ["node", "--conditions=development", "--import", "tsx", "examples/typescript/viewer/server/src/main.ts"]
