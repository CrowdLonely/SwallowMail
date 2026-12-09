import { describe, it, expect } from "vitest";
import { buildMailSrcDoc, stripRemoteImages } from "./MailReader";

describe("邮件正文深色渲染", () => {
  it("始终按浅色渲染邮件，深色只由外层反色生成", () => {
    // 若这里随主题声明 color-scheme: dark，带深色适配的邮件会切到自己的深色配色，
    // 再被 invert 翻成浅色块，正文就会出现浅色背景
    expect(buildMailSrcDoc("<p>正文</p>", true)).toContain("color-scheme: light");
    expect(buildMailSrcDoc("<p>正文</p>", false)).toContain("color-scheme: light");
  });

  it("深色模式给图片补偿反色并垫白底，透明底的深色 logo 才不会糊在深灰底上", () => {
    const doc = buildMailSrcDoc("<p>正文</p>", true);
    expect(doc).toContain("invert(1) hue-rotate(180deg) contrast(1.316)");
    expect(doc).toContain("img { background-color: #ffffff; }");
    expect(doc).toContain("invert(0.88)");
  });

  it("浅色模式不注入任何反色规则", () => {
    const doc = buildMailSrcDoc("<p>正文</p>", false);
    expect(doc).not.toContain("invert(0.88)");
    expect(doc).not.toContain("contrast(1.316)");
  });
});

describe("远程图片拦截", () => {
  it("拦掉外链图片并统计数量", () => {
    const html = `<p>正文</p>
      <img src="https://tracker.example.com/pixel.gif">
      <img src="http://cdn.example.com/banner.png">`;
    const result = stripRemoteImages(html);
    // 命中数必须大于 0，否则说明根本没走到拦截分支
    expect(result.blocked).toBe(2);
    // 只校验真正的 src 属性：data-blocked-src 前面是连字符，不会误匹配 \ssrc=
    expect(result.html).not.toMatch(/\ssrc="https:\/\/tracker\.example\.com\/pixel\.gif"/);
    expect(result.html).not.toMatch(/\ssrc="http:\/\/cdn\.example\.com\/banner\.png"/);
    // 隐藏被拦的图片，避免正文里出现破图占位
    expect(result.html).toContain("display:none");
  });

  it("保留原始地址，供用户点「显示图片」时还原", () => {
    const result = stripRemoteImages(`<img src="https://tracker.example.com/pixel.gif">`);
    expect(result.html).toContain("data-blocked-src=\"https://tracker.example.com/pixel.gif\"");
  });

  it("内嵌 cid 图片不拦，它不会产生外部请求", () => {
    const result = stripRemoteImages(`<img src="cid:logo@example.com">`);
    expect(result.blocked).toBe(0);
    expect(result.html).toContain("cid:logo@example.com");
  });

  it("没有图片或空正文时不拦截", () => {
    expect(stripRemoteImages("").blocked).toBe(0);
    expect(stripRemoteImages("<p>纯文本正文</p>").blocked).toBe(0);
  });
});