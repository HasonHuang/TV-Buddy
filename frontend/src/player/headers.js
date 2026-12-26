/** 在线播放页的请求头文本解析。 */

const HEADER_NAME = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/;

/**
 * 解析多行 `Name: Value` 请求头。
 *
 * 返回 `{ headers, error }`。空行忽略；有错误时 `headers` 为空对象。
 */
export function parseHeaderText(text) {
  const headers = {};
  const lines = String(text ?? '').split(/\r?\n/);
  for (let index = 0; index < lines.length; index += 1) {
    const raw = lines[index].trim();
    if (raw === '') continue;
    const line = index + 1;
    const separator = raw.indexOf(':');
    if (separator < 0) {
      return { headers: {}, error: `第 ${line} 行格式应为 Name: Value` };
    }
    const name = raw.slice(0, separator).trim();
    const value = raw.slice(separator + 1).trim();
    if (!HEADER_NAME.test(name)) {
      return { headers: {}, error: `第 ${line} 行请求头名称不合法` };
    }
    if (value === '') {
      return { headers: {}, error: `第 ${line} 行请求头值不能为空` };
    }
    headers[name] = value;
  }
  return { headers, error: '' };
}
