// Read the page position or pasted image in the private Chromium; never change page state.
const [port, url, field] = process.argv.slice(2);
const expressions = {
    scroll: 'window.scrollY',
    paste: '[...document.querySelectorAll("#note img")].map(img => [img.naturalWidth, img.naturalHeight])',
};
if (!Object.hasOwn(expressions, field)) throw new Error(`Unknown browser field: ${field}`);
const response = await fetch(`http://127.0.0.1:${port}/json/list`, {signal: AbortSignal.timeout(5000)});
const page = (await response.json()).find(target => target.type === 'page' && target.url === url);
if (!page) throw new Error(`Missing Chromium tab: ${url}`);
const socket = new WebSocket(page.webSocketDebuggerUrl);
try {
    const value = await new Promise((resolve, reject) => {
        const timeout = setTimeout(() => reject(new Error(`Chromium did not report ${field}`)), 5000);
        socket.addEventListener('open', () => socket.send(JSON.stringify({
            id: 1, method: 'Runtime.evaluate', params: {expression: expressions[field], returnByValue: true},
        })));
        socket.addEventListener('error', () => {
            clearTimeout(timeout);
            reject(new Error('Private DevTools connection failed'));
        });
        socket.addEventListener('message', ({data}) => {
            const answer = JSON.parse(data);
            if (answer.id !== 1) return;
            clearTimeout(timeout);
            resolve(answer.result?.result?.value);
        });
    });
    if (value === undefined) throw new Error(`Missing value for ${field}`);
    console.log(JSON.stringify(value));
} finally {
    socket.close();
}
