// Independently read the scroll position of the official docs in the private Chromium.
const [port, url] = process.argv.slice(2);
const response = await fetch(`http://127.0.0.1:${port}/json/list`, {signal: AbortSignal.timeout(5000)});
const page = (await response.json()).find(target => target.type === 'page' && target.url === url);
if (!page) throw new Error(`Missing documentation tab: ${url}`);
const socket = new WebSocket(page.webSocketDebuggerUrl);
try {
    const top = await new Promise((resolve, reject) => {
        const timeout = setTimeout(() => reject(new Error('Chromium did not report scrollY')), 5000);
        socket.addEventListener('open', () => socket.send(JSON.stringify({
            id: 1, method: 'Runtime.evaluate', params: {expression: 'window.scrollY', returnByValue: true},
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
    if (!Number.isInteger(top)) throw new Error(`Invalid scrollY: ${top}`);
    console.log(top);
} finally {
    socket.close();
}
