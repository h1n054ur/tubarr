// Serves the built docs. The www host gets a permanent redirect to the same path on the apex.
export default {
	async fetch(request, env) {
		const url = new URL(request.url);
		if (url.hostname === 'www.tubarr.com') {
			url.hostname = 'tubarr.com';
			return Response.redirect(url.toString(), 301);
		}
		return env.ASSETS.fetch(request);
	},
};
