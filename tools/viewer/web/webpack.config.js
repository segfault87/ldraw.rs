const path = require("path");
const HtmlWebpackPlugin = require("html-webpack-plugin");
const webpack = require("webpack");
const WasmPackPlugin = require("@wasm-tool/wasm-pack-plugin");
const fs = require("fs");
const os = require("os");

const LDRAW_MOUNT = "/ldraw";

function ldrawLibrary() {
  const dir = process.env.LDRAWDIR;
  if (!dir) {
    console.warn("LDRAWDIR is not set; the LDraw library will not be served.");
    return null;
  }
  const root = path.resolve(dir.replace(/^~(?=$|[\\/])/, os.homedir()));
  const find = (...names) =>
    names.map((name) => path.join(root, name)).find((p) => fs.existsSync(p));
  const library = {
    config: find("LDConfig.ldr", "ldconfig.ldr", "LDCONFIG.LDR"),
    parts: find("parts", "PARTS"),
    primitives: find("p", "P"),
  };
  for (const [name, p] of Object.entries(library)) {
    if (!p) console.warn(`LDraw library at ${root} has no ${name}.`);
  }
  return library;
}

const library = ldrawLibrary();

module.exports = {
  entry: "./index.js",
  output: {
    path: path.resolve(__dirname, "dist"),
    filename: "index.js",
  },
  plugins: [
    new HtmlWebpackPlugin({
      template: "index.html",
    }),
    new WasmPackPlugin({
      crateDirectory: path.resolve(__dirname, "."),
      extraArgs: "",
    }),
  ],
  experiments: {
    asyncWebAssembly: true,
  },
  devServer: {
    client: {
      overlay: false,
    },
    static: [
      {
        directory: path.join(__dirname, "static"),
      },
      ...[
        [library?.parts, "parts"],
        [library?.primitives, "p"],
      ]
        .filter(([directory]) => directory)
        .map(([directory, name]) => ({
          directory,
          publicPath: `${LDRAW_MOUNT}/${name}`,
          watch: false,
        })),
    ],
    setupMiddlewares: (middlewares, devServer) => {
      if (library?.config) {
        devServer.app.get(`${LDRAW_MOUNT}/LDConfig.ldr`, (_req, res) =>
          res.sendFile(library.config),
        );
      }
      return middlewares;
    },
  },
  mode: process.env.NODE_ENV || "development",
};
